//! Song metadata for "audio only" downloads (title, artist, album, year,
//! track, square cover) and music-service links (Spotify, Deezer, Apple
//! Music) mapped to YouTube Music. Port of the app's Go `music` package.

use std::sync::LazyLock;

use crate::error::{Result, bail, err};
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::net;

/// Written into the audio file's tags (the Go cores' `music.Meta` JSON).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Meta {
    /// Track title.
    pub title: String,
    /// Main artist(s).
    pub artist: String,
    /// Album.
    pub album: String,
    /// Album artist.
    pub album_artist: String,
    /// Release year (or date).
    pub year: String,
    /// Track number (0 = unknown).
    pub track: u32,
    /// Seconds.
    pub duration: f64,
    /// ISRC code, when the catalog gives one.
    pub isrc: String,
    /// Cover image URL.
    pub cover_url: String,
    /// False for video thumbnails (16:9): they get center-cropped.
    pub cover_square: bool,
    /// youtube-music | deezer | spotify | itunes | channel
    pub source: String,
    /// The license the uploader states (e.g. "Creative Commons BY 3.0
    /// (https://creativecommons.org/licenses/by/3.0/)"), written to the
    /// copyright tag. Empty when none is stated.
    pub license: String,
    /// The page the song came from, written to the comment tag.
    pub url: String,
}

impl Meta {
    /// The tags written into the audio file, in order; empty values left out.
    /// `copyright` holds the stated license and `comment` the source page, so
    /// the credit a license asks for travels with the file.
    pub fn tags(&self) -> Vec<(&'static str, String)> {
        let mut t = vec![
            ("title", self.title.clone()),
            ("artist", self.artist.clone()),
            ("album", self.album.clone()),
            ("album_artist", self.album_artist.clone()),
            ("date", self.year.clone()),
        ];
        if self.track > 0 {
            t.push(("track", self.track.to_string()));
        }
        t.push(("copyright", self.license.clone()));
        if !self.url.is_empty() {
            t.push(("comment", format!("Source: {}", self.url)));
        }
        t.retain(|(_, v)| !v.is_empty());
        t
    }

    /// "Artist - Title" (or just the title).
    pub fn file_name(&self) -> String {
        if !self.artist.is_empty()
            && !self
                .title
                .to_lowercase()
                .contains(&self.artist.to_lowercase())
        {
            format!("{} - {}", self.artist, self.title)
        } else {
            self.title.clone()
        }
    }

    /// Returns self with empty fields filled from `b`.
    fn merge(mut self, b: &Meta) -> Meta {
        fn fill(a: &mut String, b: &str) {
            if a.is_empty() {
                *a = b.to_string();
            }
        }
        fill(&mut self.title, &b.title);
        fill(&mut self.artist, &b.artist);
        fill(&mut self.album, &b.album);
        fill(&mut self.album_artist, &b.album_artist);
        fill(&mut self.year, &b.year);
        fill(&mut self.isrc, &b.isrc);
        fill(&mut self.source, &b.source);
        fill(&mut self.license, &b.license);
        fill(&mut self.url, &b.url);
        if self.track == 0 {
            self.track = b.track;
        }
        if self.duration == 0.0 {
            self.duration = b.duration;
        }
        if self.cover_url.is_empty() {
            self.cover_url = b.cover_url.clone();
            self.cover_square = b.cover_square;
        }
        self
    }
}

/// What the extractor (yt-dlp) knows about a video (the Go cores'
/// `music.Basic` JSON).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Basic {
    /// Video title.
    pub title: String,
    /// `track` field (music videos).
    pub track: String,
    /// `artist` field.
    pub artist: String,
    /// `album` field.
    pub album: String,
    /// Release year (0 = unknown).
    pub release_year: u32,
    /// Channel or uploader.
    pub uploader: String,
    /// Seconds.
    pub duration: f64,
    /// Thumbnail URL.
    pub thumbnail: String,
    /// The thumbnail is square (an album cover).
    pub thumb_square: bool,
    /// The link is a music service (YouTube Music, SoundCloud), so "Artist -
    /// Title" in the title is trusted even without a catalog match.
    pub music_context: bool,
    /// The license stated by the uploader (see [`license_from`]).
    pub license: String,
    /// The video's page.
    pub url: String,
}

// Noise that video titles add around the song name.
static NOISE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[\(\[【](?:official\s*)?(?:music\s*)?(?:video|audio|clip|visualizer|lyrics?|lyric\s*video|letra|legendado|tradução|traducao|hd|hq|4k|1080p|720p|remastered\s*\d*|videoclipe|ao vivo oficial|official)[^\)\]】]*[\)\]】]").unwrap()
});
static TRAIL_NOISE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[-\x{2013}|]\s*(?:official\s*(?:music\s*)?video|lyrics?|audio|videoclipe oficial|clipe oficial)\s*$").unwrap()
});
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
// Emoji and flags that promo channels put around the names. \p{Emoji} is not
// used: it includes the digits, '#' and '*'.
static EMOJI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Extended_Pictographic}\p{Regional_Indicator}\p{Emoji_Modifier}\x{FE0F}\x{200D}\x{20E3}]")
        .unwrap()
});
// What free-music channels add: "(No Copyright)", "(Royalty Free Music)",
// "(Music For Videos)", "(For YouTube)"...
static PROMO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[\(\[][^\)\]]*\b(?:no copyright|copyright[- ]free|royalty[- ]free|free music|free download|for videos|for youtube|music for videos)\b[^\)\]]*[\)\]]")
        .unwrap()
});
// "Song" by Artist / 'Song' by @Artist: the quoted name is the song.
static QUOTED_BY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:"|“|”|(?:^|\s)['‘])([^"“”'‘’]+?)(?:"|“|”|['’])\s+by\s+@?([^|\(\[]+?)\s*(?:$|[|\(\[]|\s[-\x{2013}\x{2014}]\s)"#)
        .unwrap()
});

/// Removes "(Official Video)", "\[Lyrics\]", "| Audio", "(No Copyright)",
/// emoji and the like.
pub fn clean_title(s: &str) -> String {
    let s = EMOJI.replace_all(s, "");
    let s = NOISE.replace_all(&s, "");
    let s = PROMO.replace_all(&s, "");
    let s = TRAIL_NOISE.replace_all(&s, "");
    SPACES.replace_all(&s, " ").trim().to_string()
}

/// `"Song" by Artist` (free-music channels name songs this way), with
/// straight or curly quotes: Some((artist, song)).
pub fn quoted_by(s: &str) -> Option<(String, String)> {
    let c = QUOTED_BY.captures(s)?;
    let title = c.get(1)?.as_str().trim();
    let artist = c.get(2)?.as_str().trim();
    (!title.is_empty() && !artist.is_empty()).then(|| (artist.to_string(), title.to_string()))
}

// "Artist - Song is under a Creative Commons BY 3.0 license."
static LICENSE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)\bis (?:released |licensed )?under (?:a |the )?(.{3,80}?) licen[cs]e\b")
        .unwrap()
});
static CC_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)https?://creativecommons\.org/(?:licenses/([a-z\-]+)/([0-9.]+)|publicdomain/zero/([0-9.]+))/?").unwrap()
});

/// The license the uploader states for the song: the "… is under a X
/// license" line of the description, the Creative Commons link in it, or
/// the site's own license field (YouTube's "Creative Commons Attribution
/// license (reuse allowed)"). Empty when none is stated.
pub fn license_from(license_field: &str, description: &str) -> String {
    let url = CC_URL.find(description).map(|m| m.as_str().to_string());
    let named = LICENSE_LINE
        .captures(description)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());
    let from_url = CC_URL.captures(description).map(|c| match c.get(1) {
        Some(kind) => format!(
            "Creative Commons {} {}",
            kind.as_str().to_uppercase(),
            c.get(2).map_or("", |v| v.as_str())
        ),
        None => "Creative Commons CC0".to_string(),
    });
    let name = named
        .or(from_url)
        .or_else(|| (!license_field.trim().is_empty()).then(|| license_field.trim().to_string()));
    match (name, url) {
        (Some(n), Some(u)) if n.to_lowercase().contains("creative commons") => format!("{n} ({u})"),
        (Some(n), _) => n,
        (None, _) => String::new(),
    }
}

/// Splits "Artist - Title" (also with an en dash, an em dash or "|").
pub fn split_artist_title(s: &str) -> Option<(String, String)> {
    for sep in [" - ", " \u{2013} ", " \u{2014} ", " | "] {
        if let Some((a, t)) = s.split_once(sep)
            && !a.trim().is_empty()
            && !t.trim().is_empty()
        {
            return Some((a.trim().to_string(), t.trim().to_string()));
        }
    }
    None
}

/// Lowercases, strips accents/punctuation and "feat." credits, for
/// comparisons ("Beyoncé (feat. X)" ~ "beyonce").
fn normalize(s: &str) -> String {
    let mut s = s.to_lowercase();
    for cut in [
        " feat.",
        " feat ",
        " ft.",
        " ft ",
        " featuring ",
        " (with ",
        " (feat",
        " [feat",
    ] {
        if let Some(i) = s.find(cut)
            && i > 0
        {
            s.truncate(i);
        }
    }
    let mut out = String::with_capacity(s.len());
    for c in s.nfd() {
        if is_combining_mark(c) {
            continue;
        }
        if c.is_alphanumeric() {
            out.push(c);
        } else if c.is_whitespace() {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The share of a's words found in b (0..1).
fn similarity(a: &str, b: &str) -> f64 {
    let (na, nb) = (normalize(a), normalize(b));
    let wa: Vec<&str> = na.split_whitespace().collect();
    let wb: std::collections::HashSet<&str> = nb.split_whitespace().collect();
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    wa.iter().filter(|w| wb.contains(*w)).count() as f64 / wa.len() as f64
}

// Versions that are usually not what the user wants unless asked for.
const VARIANT_WORDS: [&str; 17] = [
    "live",
    "ao vivo",
    "en directo",
    "remix",
    "cover",
    "karaoke",
    "instrumental",
    "acoustic",
    "acustico",
    "sped up",
    "slowed",
    "nightcore",
    "8d",
    "piano",
    "pianoforte",
    "reverb",
    "version",
];

fn variant_penalty(candidate: &str, wanted: &str) -> f64 {
    let (c, w) = (normalize(candidate), normalize(wanted));
    VARIANT_WORDS
        .iter()
        .filter(|v| c.contains(*v) && !w.contains(*v))
        .count() as f64
        * 0.5
}

/// Builds the best metadata for a song:
///  1. extractor fields (YouTube Music gives track/artist/album/year);
///  2. "Artist - Title" parsed from the cleaned video title;
///  3. an iTunes/Deezer match (duration within ±3 s, similar title/artist)
///     fills album, year, track number and a 1000×1000 cover;
///  4. otherwise the channel name and the video thumbnail (center-cropped).
///
/// `link` (from a Spotify/Apple/Deezer link) wins over everything.
pub fn resolve(b: &Basic, link: Option<&Meta>) -> Meta {
    let channel = b.uploader.trim_end_matches(" - Topic").to_string();
    let mut m = Meta {
        duration: b.duration,
        cover_url: b.thumbnail.clone(),
        cover_square: b.thumb_square,
        source: "channel".into(),
        license: b.license.clone(),
        url: b.url.clone(),
        ..Default::default()
    };
    // `"Song" by Artist` is stated by the uploader, not guessed: it stays
    // even without a catalog match.
    let mut stated = false;
    if !b.track.is_empty() && !b.artist.is_empty() {
        m.title = b.track.clone();
        m.artist = b.artist.clone();
        m.album = b.album.clone();
        m.source = "youtube-music".into();
        if b.release_year > 0 {
            m.year = b.release_year.to_string();
        }
    } else {
        let clean = clean_title(&b.title);
        if let Some((a, t)) = quoted_by(&clean) {
            m.artist = a;
            m.title = t;
            stated = true;
        } else {
            match split_artist_title(&clean) {
                Some((a, t)) => {
                    m.artist = a;
                    m.title = t;
                }
                None => {
                    m.title = clean;
                    m.artist = channel.clone();
                }
            }
        }
    }
    // "Artist - Title" is only a guess; without a catalog match it is undone
    // (e.g. "Big Buck Bunny - Official Short Film" is not artist + song).
    let unsplit = Meta {
        title: clean_title(&b.title),
        artist: channel,
        duration: b.duration,
        cover_url: b.thumbnail.clone(),
        cover_square: b.thumb_square,
        source: "channel".into(),
        license: b.license.clone(),
        url: b.url.clone(),
        ..Default::default()
    };
    let guessed = !stated && m.source == "channel" && m.title != unsplit.title;
    if let Some(l) = link {
        m = l.clone().merge(&m);
    }

    // iTunes tends to return the original album (Deezer often a
    // compilation): both are queried in parallel, iTunes wins and Deezer
    // fills the gaps.
    let (it, dz) = std::thread::scope(|s| {
        let q = &m;
        let it = s.spawn(move || itunes_match(q));
        let dz = s.spawn(move || deezer_match(q));
        (
            it.join().ok().and_then(|r| r.ok().flatten()),
            dz.join().ok().and_then(|r| r.ok().flatten()),
        )
    });
    let found = match (it, dz) {
        (Some(i), Some(d)) => Some(i.merge(&d)),
        (Some(i), None) => Some(i),
        (None, d) => d,
    };
    if found.is_none() && guessed && link.is_none() && !b.music_context {
        m = unsplit;
    }
    if let Some(d) = found {
        if link.is_some() {
            m = m.merge(&d); // keep the link's names, fill the gaps
            if !m.cover_square {
                m.cover_url = d.cover_url.clone();
                m.cover_square = true;
            }
        } else {
            // The catalog's names are the canonical ones (proper case).
            m = d.merge(&m);
        }
    }
    if m.album_artist.is_empty() {
        m.album_artist = m.artist.clone();
    }
    m
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeezerArtist {
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeezerAlbum {
    title: String,
    cover_xl: Option<String>,
    release_date: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeezerTrack {
    id: i64,
    title: String,
    duration: f64,
    isrc: Option<String>,
    track_position: Option<u32>,
    release_date: Option<String>,
    artist: DeezerArtist,
    album: DeezerAlbum,
}

impl DeezerTrack {
    fn meta(&self) -> Meta {
        let mut m = Meta {
            title: self.title.clone(),
            artist: self.artist.name.clone(),
            album: self.album.title.clone(),
            track: self.track_position.unwrap_or(0),
            duration: self.duration,
            isrc: self.isrc.clone().unwrap_or_default(),
            cover_url: self.album.cover_xl.clone().unwrap_or_default(),
            cover_square: true,
            source: "deezer".into(),
            ..Default::default()
        };
        for r in [&self.release_date, &self.album.release_date]
            .into_iter()
            .flatten()
        {
            if r.len() >= 4 {
                m.year = r[..4].to_string();
                break;
            }
        }
        m
    }
}

fn query_of(m: &Meta) -> String {
    format!("{} {}", m.artist, m.title).trim().to_string()
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Title both ways (2) + artist (2), minus variant penalties.
fn match_score(m: &Meta, title: &str, artist: &str) -> f64 {
    let mut score = similarity(&m.title, title) + similarity(title, &m.title);
    if !m.artist.is_empty() {
        score += 2.0 * similarity(artist, &m.artist).max(similarity(&m.artist, artist));
    }
    score - variant_penalty(title, &m.title)
}

/// Searches Deezer's public API and accepts a result only when title and
/// artist are similar and the duration agrees (±3 s), so a wrong song never
/// gets tagged.
fn deezer_match(m: &Meta) -> Result<Option<Meta>> {
    if m.title.is_empty() {
        return Ok(None);
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Search {
        data: Vec<DeezerTrack>,
    }
    let res: Search = net::get_json(
        &format!(
            "https://api.deezer.com/search?limit=10&q={}",
            enc(&query_of(m))
        ),
        &net::Headers::new(),
    )?;
    let mut best: Option<&DeezerTrack> = None;
    let mut best_score = 0.0;
    for t in &res.data {
        if m.duration > 0.0 && (t.duration - m.duration).abs() > 3.0 {
            continue;
        }
        let score = match_score(m, &t.title, &t.artist.name);
        if score > best_score {
            best = Some(t);
            best_score = score;
        }
    }
    let Some(best) = best.filter(|_| best_score >= 2.5) else {
        return Ok(None);
    };
    // The search result lacks track number / release date.
    let full: Result<DeezerTrack> = net::get_json(
        &format!("https://api.deezer.com/track/{}", best.id),
        &net::Headers::new(),
    );
    Ok(Some(match full {
        Ok(f) if f.id != 0 => f.meta(),
        _ => best.meta(),
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ItunesTrack {
    kind: String,
    track_name: String,
    artist_name: String,
    collection_name: String,
    artwork_url100: String,
    track_time_millis: f64,
    release_date: String,
    track_number: u32,
}

impl ItunesTrack {
    fn meta(&self) -> Meta {
        Meta {
            title: self.track_name.clone(),
            artist: self.artist_name.clone(),
            album_artist: self.artist_name.clone(),
            album: self.collection_name.clone(),
            track: self.track_number,
            duration: self.track_time_millis / 1000.0,
            source: "itunes".into(),
            cover_square: true,
            // Artwork URLs encode the size; ask for 1000×1000.
            cover_url: self.artwork_url100.replacen("100x100bb", "1000x1000bb", 1),
            year: self.release_date.get(..4).unwrap_or("").to_string(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ItunesResults {
    results: Vec<ItunesTrack>,
}

/// Searches the iTunes Store with the same acceptance rules as Deezer.
fn itunes_match(m: &Meta) -> Result<Option<Meta>> {
    if m.title.is_empty() {
        return Ok(None);
    }
    let r: ItunesResults = net::get_json(
        &format!(
            "https://itunes.apple.com/search?entity=song&limit=10&term={}",
            enc(&query_of(m))
        ),
        &net::Headers::new(),
    )?;
    let mut best: Option<&ItunesTrack> = None;
    let mut best_score = 0.0;
    for t in &r.results {
        let dur = t.track_time_millis / 1000.0;
        if m.duration > 0.0 && (dur - m.duration).abs() > 3.0 {
            continue;
        }
        let score = match_score(m, &t.track_name, &t.artist_name);
        // Same song on several albums: the store lists the original first,
        // so only a strictly better score replaces an earlier result.
        if score > best_score {
            best = Some(t);
            best_score = score;
        }
    }
    Ok(best.filter(|_| best_score >= 2.5).map(ItunesTrack::meta))
}

// ------------------------------------------------------- service links

static SPOTIFY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"open\.spotify\.com/(?:intl-[a-z-]+/)?track/([A-Za-z0-9]{22})").unwrap()
});
static DEEZER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"deezer\.com/(?:[a-z]{2}/)?track/(\d+)").unwrap());
static APPLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"music\.apple\.com/.*[?&]i=(\d+)|music\.apple\.com/[a-z]{2}/song/[^/]+/(\d+)")
        .unwrap()
});
static NEXT_DATA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<script id="__NEXT_DATA__" type="application/json">(.*?)</script>"#).unwrap()
});

/// Reads a track's metadata from its music-service page/API. Short links
/// (spotify.link, deezer.page.link) are followed first.
pub fn from_link(link: &str) -> Result<Meta> {
    let mut link = link.to_string();
    if link.contains("spotify.link") || link.contains("page.link") {
        link = net::resolve_redirects(&link)?;
    }
    if let Some(c) = SPOTIFY.captures(&link) {
        return from_spotify(&c[1]);
    }
    if let Some(c) = DEEZER.captures(&link) {
        return from_deezer(&c[1]);
    }
    if let Some(c) = APPLE.captures(&link) {
        let id = c.get(1).or(c.get(2)).map(|m| m.as_str()).unwrap_or("");
        return from_itunes(id);
    }
    bail!("not a Spotify/Deezer/Apple Music track link")
}

fn from_spotify(id: &str) -> Result<Meta> {
    let (body, _) = net::get_bytes(
        &format!("https://open.spotify.com/embed/track/{id}"),
        &net::Headers::new(),
        4 << 20,
    )
    .map_err(|e| err!("spotify: {e}"))?;
    let page = String::from_utf8_lossy(&body);
    let data = NEXT_DATA
        .captures(&page)
        .ok_or_else(|| err!("spotify: page without track data"))?;
    let v: serde_json::Value = serde_json::from_str(&data[1])?;
    let e = &v["props"]["pageProps"]["state"]["data"]["entity"];
    let name = e["name"].as_str().unwrap_or_default();
    if name.is_empty() {
        bail!("spotify: track without a name");
    }
    let artists: Vec<String> = e["artists"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut m = Meta {
        title: name.into(),
        duration: e["duration"].as_f64().unwrap_or(0.0) / 1000.0,
        source: "spotify".into(),
        cover_square: true,
        artist: artists.join(", "),
        album_artist: artists.first().cloned().unwrap_or_default(),
        year: e["releaseDate"]["isoString"]
            .as_str()
            .and_then(|s| s.get(..4))
            .unwrap_or("")
            .into(),
        ..Default::default()
    };
    let mut best = 0;
    for img in e["visualIdentity"]["image"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let w = img["maxWidth"].as_u64().unwrap_or(0);
        if w > best {
            best = w;
            m.cover_url = img["url"].as_str().unwrap_or_default().into();
        }
    }
    Ok(m)
}

fn from_deezer(id: &str) -> Result<Meta> {
    let t: DeezerTrack = net::get_json(
        &format!("https://api.deezer.com/track/{id}"),
        &net::Headers::new(),
    )
    .map_err(|_| err!("deezer: track {id} not found"))?;
    if t.id == 0 {
        bail!("deezer: track {id} not found");
    }
    Ok(t.meta())
}

fn from_itunes(id: &str) -> Result<Meta> {
    let r: ItunesResults = net::get_json(
        &format!("https://itunes.apple.com/lookup?id={id}"),
        &net::Headers::new(),
    )
    .map_err(|e| err!("apple music: {e}"))?;
    r.results
        .iter()
        .find(|t| t.kind == "song")
        .map(ItunesTrack::meta)
        .ok_or_else(|| err!("apple music: track not found"))
}

/// A YouTube Music "songs" search for the track (run it flat).
pub fn search_url(m: &Meta) -> String {
    format!(
        "https://music.youtube.com/search?q={}#songs",
        enc(&query_of(m))
    )
}

// Qualifiers that name the same recording ("One More Time (Radio Edit)" is
// Daft Punk's single on YouTube Music).
static NEUTRAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[\(\[][^\)\]]*(?:radio edit|remaster(?:ed)?|original mix|album version|single version|explicit|clean|mono|stereo)[^\)\]]*[\)\]]").unwrap()
});

/// Orders the entries of a flat YouTube Music search by title similarity,
/// penalizing live/remix/cover versions the user did not ask for. The caller
/// verifies the duration after the full extraction.
pub fn candidates(search_json: &[u8], m: &Meta, max: usize) -> Result<Vec<String>> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Entry {
        id: Option<String>,
        url: Option<String>,
        title: Option<String>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Search {
        entries: Vec<Entry>,
    }
    let r: Search = serde_json::from_slice(search_json)?;
    let mut cs: Vec<(String, f64, usize)> = Vec::new();
    for (i, e) in r.entries.iter().enumerate() {
        let url = match (&e.url, &e.id) {
            (Some(u), _) if !u.is_empty() => u.clone(),
            (_, Some(id)) if !id.is_empty() => format!("https://music.youtube.com/watch?v={id}"),
            _ => continue,
        };
        let t = NEUTRAL.replace_all(e.title.as_deref().unwrap_or(""), "");
        let want = NEUTRAL.replace_all(&m.title, "");
        let score = similarity(&want, &t) + similarity(&t, &want) - variant_penalty(&t, &want);
        cs.push((url, score, i));
    }
    // Score first; YouTube's own ranking breaks ties.
    cs.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.cmp(&b.2)));
    let out: Vec<String> = cs
        .into_iter()
        .filter(|c| c.1 >= 1.0) // at least the title roughly matches
        .take(max)
        .map(|c| c.0)
        .collect();
    if out.is_empty() {
        bail!("no version of \"{}\" found on YouTube Music", m.file_name());
    }
    Ok(out)
}

/// Accepts a found recording within ±5 s of the wanted one.
pub fn duration_matches(want: f64, got: f64) -> bool {
    want == 0.0 || got == 0.0 || (got - want).abs() < 5.0
}

/// Chooses among fully extracted candidates (artist, duration), in search
/// order: the duration must match; then the artist closest to the track's
/// wins, the search order breaking ties. Flat search results carry no
/// artist, so a cover with the exact title can outrank the original there.
pub fn pick_recording(m: &Meta, found: &[(String, f64)]) -> Option<usize> {
    let artist_score = |a: &str| {
        if m.artist.is_empty() {
            0.0
        } else {
            similarity(a, &m.artist).max(similarity(&m.artist, a))
        }
    };
    found
        .iter()
        .enumerate()
        .filter(|(_, (_, d))| duration_matches(m.duration, *d))
        .max_by(|(ia, (a, _)), (ib, (b, _))| {
            artist_score(a).total_cmp(&artist_score(b)).then(ib.cmp(ia))
        })
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_titles() {
        assert_eq!(
            clean_title("Artist - Song (Official Music Video)"),
            "Artist - Song"
        );
        assert_eq!(clean_title("Song [Lyrics]  | Audio"), "Song");
        assert_eq!(clean_title("Música (Clipe Oficial)"), "Música");
        assert_eq!(clean_title("Song (Remix)"), "Song (Remix)");
        assert_eq!(clean_title("Música - Clipe Oficial"), "Música");
        assert_eq!(clean_title("Song 【Official Video】"), "Song");
    }

    #[test]
    fn cleans_free_music_titles() {
        assert_eq!(
            clean_title(
                "\u{2604}\u{FE0F} Free Ambient Music - \"Eden\" by Onycs \u{1F1EB}\u{1F1F7}"
            ),
            "Free Ambient Music - \"Eden\" by Onycs"
        );
        assert_eq!(
            clean_title("Dark Ambient Music (No Copyright)"),
            "Dark Ambient Music"
        );
        assert_eq!(
            clean_title("Space (Royalty Free Music) - \"SPACE\" by Rexlambo"),
            "Space - \"SPACE\" by Rexlambo"
        );
        assert_eq!(
            clean_title("Movie Trailer Music (Copyright Free)"),
            "Movie Trailer Music"
        );
        // Digits, '#' and '*' are not emoji here.
        assert_eq!(clean_title("Song #1 * 2"), "Song #1 * 2");
    }

    #[test]
    fn finds_quoted_song_by_artist() {
        let q = |s: &str| quoted_by(&clean_title(s));
        assert_eq!(
            q(
                "\u{1F315} Free Dark Space Music (For Videos) - \"A few jumps away\" by Arthur Vyncke \u{1F1E7}\u{1F1EA}"
            ),
            Some(("Arthur Vyncke".into(), "A few jumps away".into()))
        );
        assert_eq!(
            q(
                "'Dystopia' by Neutrin05 \u{1F1FA}\u{1F1F8} | \u{1F479} Calm Dark Electronic Music (No Copyright)"
            ),
            Some(("Neutrin05".into(), "Dystopia".into()))
        );
        assert_eq!(
            q(
                "\u{1F539} Free Ambient Atmospheric Music - \"Fragments\" by @Nomyn  \u{1F1EB}\u{1F1F7}"
            ),
            Some(("Nomyn".into(), "Fragments".into()))
        );
        assert_eq!(
            q(
                "Synthwave (Royalty Free Music) - \u{201C}TRAVELERS\u{201D} by Devyzed & Ghostrifter"
            ),
            Some(("Devyzed & Ghostrifter".into(), "TRAVELERS".into()))
        );
        assert_eq!(q("Don't Stop Me Now"), None);
        assert_eq!(q("Queen - Don't Stop Me Now"), None);
    }

    #[test]
    fn reads_the_stated_license() {
        let d = "License:\nThis song is free to use...\nOnycs - Eden is under a Creative Commons BY 3.0 license.\nhttps://creativecommons.org/licenses/by/3.0/\n";
        assert_eq!(
            license_from("", d),
            "Creative Commons BY 3.0 (https://creativecommons.org/licenses/by/3.0/)"
        );
        assert_eq!(
            license_from(
                "",
                "Nyoko - Flowing Into The Darkness is under a YouTube Free license."
            ),
            "YouTube Free"
        );
        assert_eq!(
            license_from(
                "",
                "Creative Commons \u{2014} Attribution-NoDerivs 3.0 Unported\nhttps://creativecommons.org/licenses/by-nd/3.0/"
            ),
            "Creative Commons BY-ND 3.0 (https://creativecommons.org/licenses/by-nd/3.0/)"
        );
        assert_eq!(
            license_from(
                "Creative Commons Attribution license (reuse allowed)",
                "no license here"
            ),
            "Creative Commons Attribution license (reuse allowed)"
        );
        assert_eq!(license_from("", "just a song"), "");
    }

    #[test]
    fn tags_carry_license_and_source() {
        let m = Meta {
            title: "Eden".into(),
            artist: "Onycs".into(),
            license: "Creative Commons BY 3.0".into(),
            url: "https://www.youtube.com/watch?v=x".into(),
            ..Default::default()
        };
        let t = m.tags();
        assert!(t.contains(&("copyright", "Creative Commons BY 3.0".into())));
        assert!(t.contains(&(
            "comment",
            "Source: https://www.youtube.com/watch?v=x".into()
        )));
        assert!(!t.iter().any(|(k, _)| *k == "album"));
    }

    #[test]
    fn splits_artist_and_title() {
        assert_eq!(
            split_artist_title("Daft Punk \u{2013} One More Time"),
            Some(("Daft Punk".into(), "One More Time".into()))
        );
        assert_eq!(split_artist_title("Just a title"), None);
        assert_eq!(split_artist_title(" - x"), None);
    }

    #[test]
    fn normalizes_accents_and_feats() {
        assert_eq!(normalize("Beyoncé (feat. Jay-Z)"), "beyonce");
        assert_eq!(normalize("  Ação!  Já "), "acao ja");
        assert!((similarity("one more time", "One More Time (Radio Edit)") - 1.0).abs() < 1e-9);
        assert_eq!(similarity("", "x"), 0.0);
    }

    #[test]
    fn penalizes_unwanted_versions() {
        assert_eq!(variant_penalty("Song (Live)", "Song"), 0.5);
        assert_eq!(variant_penalty("Song (Live)", "Song Live"), 0.0);
        assert_eq!(variant_penalty("Song (Live Remix)", "Song"), 1.0);
    }

    #[test]
    fn file_names() {
        let mut m = Meta {
            title: "Song".into(),
            artist: "Band".into(),
            ..Default::default()
        };
        assert_eq!(m.file_name(), "Band - Song");
        m.title = "Band - Song".into();
        assert_eq!(m.file_name(), "Band - Song");
        m.artist.clear();
        assert_eq!(m.file_name(), "Band - Song");
    }

    #[test]
    fn merge_fills_gaps_only() {
        let a = Meta {
            title: "A".into(),
            ..Default::default()
        };
        let b = Meta {
            title: "B".into(),
            album: "X".into(),
            track: 3,
            cover_url: "c".into(),
            cover_square: true,
            ..Default::default()
        };
        let m = a.merge(&b);
        assert_eq!((m.title.as_str(), m.album.as_str(), m.track), ("A", "X", 3));
        assert!(m.cover_square);
    }

    #[test]
    fn service_link_patterns() {
        assert_eq!(
            &SPOTIFY
                .captures("https://open.spotify.com/intl-pt/track/4uLU6hMCjMI75M1A2tKUQC?si=x")
                .unwrap()[1],
            "4uLU6hMCjMI75M1A2tKUQC"
        );
        assert_eq!(
            &DEEZER
                .captures("https://www.deezer.com/br/track/3135556")
                .unwrap()[1],
            "3135556"
        );
        let c = APPLE
            .captures("https://music.apple.com/us/album/x/1440?i=1440857")
            .unwrap();
        assert_eq!(c.get(1).unwrap().as_str(), "1440857");
        let c = APPLE
            .captures("https://music.apple.com/br/song/x/1440857")
            .unwrap();
        assert_eq!(c.get(2).unwrap().as_str(), "1440857");
    }

    #[test]
    fn search_candidates_ranked() {
        let m = Meta {
            title: "One More Time".into(),
            artist: "Daft Punk".into(),
            ..Default::default()
        };
        let js = br#"{"entries":[
            {"id":"a","title":"One More Time (Live)"},
            {"url":"https://music.youtube.com/watch?v=b","title":"One More Time"},
            {"id":"c","title":"Something Else"}]}"#;
        let c = candidates(js, &m, 3).unwrap();
        // Neutral qualifiers tie with the exact title; search order breaks it.
        let js2 = br#"{"entries":[
            {"id":"x","title":"\u30ef\u30f3 - One More Time (feat. Y)"},
            {"id":"r","title":"One More Time (Radio Edit)"},
            {"id":"e","title":"One More Time"}]}"#;
        assert_eq!(
            candidates(js2, &m, 2).unwrap(),
            vec![
                "https://music.youtube.com/watch?v=r",
                "https://music.youtube.com/watch?v=e"
            ]
        );
        assert_eq!(
            c,
            vec![
                "https://music.youtube.com/watch?v=b",
                "https://music.youtube.com/watch?v=a"
            ]
        );
        assert!(candidates(br#"{"entries":[]}"#, &m, 3).is_err());
        assert!(
            search_url(&m)
                .starts_with("https://music.youtube.com/search?q=Daft+Punk+One+More+Time")
        );
    }

    #[test]
    fn picks_the_original_recording() {
        let m = Meta {
            title: "One More Time".into(),
            artist: "Daft Punk".into(),
            duration: 320.0,
            ..Default::default()
        };
        let found = vec![
            ("Jamie Mercer".to_string(), 137.0),
            ("Various Artists".to_string(), 318.0),
            ("Daft Punk".to_string(), 320.0),
            ("Daft Punk".to_string(), 321.0),
        ];
        assert_eq!(pick_recording(&m, &found), Some(2));
        assert_eq!(pick_recording(&m, &found[..2]), Some(1)); // duration only
        assert_eq!(pick_recording(&m, &found[..1]), None);
    }

    #[test]
    fn durations() {
        assert!(duration_matches(200.0, 204.0));
        assert!(!duration_matches(200.0, 206.0));
        assert!(duration_matches(0.0, 100.0));
    }

    #[test]
    #[ignore = "network: iTunes/Deezer"]
    fn resolve_from_catalogs() {
        let b = Basic {
            title: "Daft Punk - One More Time (Official Video)".into(),
            uploader: "Daft Punk".into(),
            duration: 320.0,
            ..Default::default()
        };
        let m = resolve(&b, None);
        assert_eq!(m.artist, "Daft Punk");
        assert!(m.cover_square);
    }
}

pub mod clips;

#[cfg(test)]
mod extra_tests;
