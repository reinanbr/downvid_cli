//! Reads a public post from X (Twitter) through the syndication endpoint that
//! powers embedded tweets (no login, no API key) and turns it into the
//! compact model the tweet screenshot tool draws: text split into styled
//! segments, author, counts, media with their MP4 variants, link card and one
//! level of quoted post.
//!
//! Port of the web backend's Go `tweet` package; the serialized JSON is the
//! same.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, ErrorCode};
use crate::net::{self, Headers};

/// Errors a lookup can end with; the API maps each one to an error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TweetError {
    /// The input is not a link to a post on X.
    BadUrl,
    /// The post does not exist or was deleted.
    NotFound,
    /// The post is not public (protected account, age restricted or withheld).
    Unavailable,
    /// X did not answer the lookup (the text says why).
    Upstream(String),
}

impl fmt::Display for TweetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TweetError::BadUrl => f.write_str("not a link to a post on X"),
            TweetError::NotFound => f.write_str("the post does not exist or was deleted"),
            TweetError::Unavailable => f.write_str(
                "the post is not public (protected account, age restricted or withheld)",
            ),
            TweetError::Upstream(m) => write!(f, "X did not answer the lookup: {m}"),
        }
    }
}

impl std::error::Error for TweetError {}

impl From<TweetError> for Error {
    fn from(e: TweetError) -> Self {
        match e {
            TweetError::BadUrl => Error::Invalid(e.to_string()),
            TweetError::NotFound => Error::extract(ErrorCode::NotFound, e.to_string()),
            TweetError::Unavailable => Error::extract(ErrorCode::LoginRequired, e.to_string()),
            TweetError::Upstream(_) => Error::Network(e.to_string()),
        }
    }
}

/// An instant with its UTC offset, serialized as an RFC 3339 string exactly
/// like Go's `time.Time` (fractional seconds without trailing zeros, `Z` for
/// UTC). The default is Go's zero time, `0001-01-01T00:00:00Z`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    /// Seconds since the Unix epoch (UTC).
    pub unix: i64,
    /// Nanoseconds after the second (0 to 999999999).
    pub nanos: u32,
    /// The offset from UTC, in seconds, that the text carried.
    pub offset_secs: i32,
}

/// Seconds from the Unix epoch to 0001-01-01T00:00:00Z.
const ZERO_UNIX: i64 = -62_135_596_800;

impl Default for Timestamp {
    fn default() -> Self {
        Timestamp {
            unix: ZERO_UNIX,
            nanos: 0,
            offset_secs: 0,
        }
    }
}

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date (year, month, day) of a day count since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

impl Timestamp {
    /// Parses an RFC 3339 time (`2022-10-26T18:45:58.000Z`, offsets such as
    /// `+02:00` accepted). `None` when the text is not one.
    pub fn parse(s: &str) -> Option<Timestamp> {
        let b = s.as_bytes();
        let num = |from: usize, to: usize| -> Option<i64> {
            let part = b.get(from..to)?;
            if !part.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(part).ok()?.parse().ok()
        };
        if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
            return None;
        }
        if !matches!(b[10], b'T' | b't' | b' ') {
            return None;
        }
        let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
        let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
        if !(1..=12).contains(&mo)
            || d < 1
            || d > days_in_month(y, mo)
            || h > 23
            || mi > 59
            || sec > 59
        {
            return None;
        }
        let mut i = 19;
        let mut nanos = 0u32;
        if b[i] == b'.' {
            let start = i + 1;
            i = start;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == start {
                return None;
            }
            let mut frac = s[start..i].to_string();
            frac.truncate(9);
            while frac.len() < 9 {
                frac.push('0');
            }
            nanos = frac.parse().ok()?;
        }
        let offset_secs = match b.get(i)? {
            b'Z' | b'z' if i + 1 == b.len() => 0,
            sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
                let oh = num(i + 1, i + 3)?;
                let om = num(i + 4, i + 6)?;
                if oh > 23 || om > 59 {
                    return None;
                }
                let v = (oh * 3600 + om * 60) as i32;
                if *sign == b'-' { -v } else { v }
            }
            _ => return None,
        };
        let local = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec;
        Some(Timestamp {
            unix: local - i64::from(offset_secs),
            nanos,
            offset_secs,
        })
    }

    /// The RFC 3339 text, the way Go writes a `time.Time`.
    pub fn to_rfc3339(&self) -> String {
        let local = self.unix + i64::from(self.offset_secs);
        let (y, mo, d) = civil_from_days(local.div_euclid(86_400));
        let rem = local.rem_euclid(86_400);
        let mut out = format!(
            "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}",
            rem / 3600,
            rem % 3600 / 60,
            rem % 60
        );
        if self.nanos != 0 {
            let frac = format!("{:09}", self.nanos);
            out.push('.');
            out.push_str(frac.trim_end_matches('0'));
        }
        if self.offset_secs == 0 {
            out.push('Z');
        } else {
            let a = self.offset_secs.abs();
            let sign = if self.offset_secs < 0 { '-' } else { '+' };
            out.push_str(&format!("{sign}{:02}:{:02}", a / 3600, a % 3600 / 60));
        }
        out
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_rfc3339())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Timestamp::parse(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid RFC 3339 time: {s:?}")))
    }
}

/// Deserializes `null` (as Go does for any field) to the default value.
fn nz<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// One run of the post text: plain text or an entity drawn in the accent
/// color (mention, hashtag, cashtag or link).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Segment {
    /// `text`, `mention`, `hashtag`, `cashtag` or `url`.
    #[serde(rename = "type", deserialize_with = "nz")]
    pub kind: String,
    /// What is drawn.
    #[serde(deserialize_with = "nz")]
    pub text: String,
}

impl Segment {
    fn new(kind: &str, text: impl Into<String>) -> Segment {
        Segment {
            kind: kind.into(),
            text: text.into(),
        }
    }
}

/// Who posted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Author {
    /// Display name.
    #[serde(deserialize_with = "nz")]
    pub name: String,
    /// Handle without the `@`.
    #[serde(deserialize_with = "nz")]
    pub handle: String,
    /// Avatar image URL.
    #[serde(deserialize_with = "nz")]
    pub avatar: String,
    /// `blue`, `business`, `government` or empty (none).
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub verified: String,
    /// Square avatars belong to organizations (rounded square, not a circle).
    #[serde(skip_serializing_if = "is_false", deserialize_with = "nz")]
    pub square_avatar: bool,
    /// The small badge image of an affiliated organization.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub affiliate: String,
}

/// One MP4 file of a video.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Variant {
    /// The file.
    #[serde(deserialize_with = "nz")]
    pub url: String,
    /// Bits per second.
    #[serde(deserialize_with = "nz")]
    pub bitrate: i64,
    /// Pixel width (0: unknown).
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "nz")]
    pub width: i64,
    /// Pixel height (0: unknown).
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "nz")]
    pub height: i64,
}

/// A photo, a video or an animated GIF (X stores GIFs as MP4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Media {
    /// `photo`, `video` or `gif`.
    #[serde(rename = "type", deserialize_with = "nz")]
    pub kind: String,
    /// The photo, or the video's poster frame.
    #[serde(deserialize_with = "nz")]
    pub url: String,
    /// Pixel width.
    #[serde(deserialize_with = "nz")]
    pub width: i64,
    /// Pixel height.
    #[serde(deserialize_with = "nz")]
    pub height: i64,
    /// Length of a video or GIF.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "nz")]
    pub duration_ms: i64,
    /// MP4 files only, by bitrate (lowest first).
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nz")]
    pub variants: Vec<Variant>,
}

impl Media {
    /// Picks the file to render into a `w` x `h` box: the lightest one that
    /// still covers the box, else the best there is.
    pub fn variant_for(&self, w: i64, h: i64) -> Option<&Variant> {
        self.variants
            .iter()
            .find(|v| v.width > 0 && v.height > 0 && (v.width >= w || v.height >= h))
            .or_else(|| self.variants.last())
    }
}

/// A link preview.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Card {
    /// `summary_large_image` (else the small summary card).
    #[serde(deserialize_with = "nz")]
    pub large: bool,
    /// Title.
    #[serde(deserialize_with = "nz")]
    pub title: String,
    /// Description.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub description: String,
    /// The site's domain.
    #[serde(deserialize_with = "nz")]
    pub domain: String,
    /// Preview image URL.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub image: String,
    /// Preview image width.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "nz")]
    pub image_width: i64,
    /// Preview image height.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "nz")]
    pub image_height: i64,
}

/// The drawing model of a post.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Tweet {
    /// The post id.
    #[serde(deserialize_with = "nz")]
    pub id: String,
    /// Canonical link on x.com.
    #[serde(deserialize_with = "nz")]
    pub url: String,
    /// When it was posted.
    #[serde(deserialize_with = "nz")]
    pub created_at: Timestamp,
    /// Language code.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub lang: String,
    /// Who posted.
    #[serde(deserialize_with = "nz")]
    pub author: Author,
    /// The visible text (never null in JSON: clients read its length).
    #[serde(deserialize_with = "nz")]
    pub segments: Vec<Segment>,
    /// Like count.
    #[serde(deserialize_with = "nz")]
    pub likes: i64,
    /// Reply count.
    #[serde(deserialize_with = "nz")]
    pub replies: i64,
    /// The post was edited.
    #[serde(skip_serializing_if = "is_false", deserialize_with = "nz")]
    pub edited: bool,
    /// The post is flagged as possibly sensitive.
    #[serde(skip_serializing_if = "is_false", deserialize_with = "nz")]
    pub sensitive: bool,
    /// Attached photos, videos and GIFs.
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nz")]
    pub media: Vec<Media>,
    /// Link preview (only when there is no media).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<Card>,
    /// The quoted post (one level).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quoted: Option<Box<Tweet>>,
}

impl Tweet {
    /// Whether the post has a video or GIF.
    pub fn has_video(&self) -> bool {
        self.media.iter().any(|m| m.kind != "photo")
    }
}

static ID_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{1,25}$").expect("regex"));
static STATUS_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:status|statuses)/([0-9]{1,25})").expect("regex"));

/// Every host that serves X posts at the usual paths: the site itself,
/// mobile, and the embed fixers people share (fxtwitter, vxtwitter...).
const HOSTS: [&str; 10] = [
    "x.com",
    "twitter.com",
    "mobile.twitter.com",
    "mobile.x.com",
    "fxtwitter.com",
    "fixupx.com",
    "vxtwitter.com",
    "fixvx.com",
    "twittpr.com",
    "nitter.net",
];

/// Returns the post id in a link to a post (or a bare id).
pub fn parse_id(input: &str) -> Result<String, TweetError> {
    let s = input.trim();
    if ID_ONLY.is_match(s) {
        return Ok(s.to_string());
    }
    let full = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let u = url::Url::parse(&full).map_err(|_| TweetError::BadUrl)?;
    let host = u.host_str().unwrap_or("").to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if !HOSTS.contains(&host) {
        return Err(TweetError::BadUrl);
    }
    STATUS_ID
        .captures(u.path())
        .map(|c| c[1].to_string())
        .ok_or(TweetError::BadUrl)
}

fn base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut digits = Vec::new();
    while n > 0 {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
    }
    digits.iter().rev().collect()
}

/// The value the embed widget sends with each lookup:
/// `(id / 1e15) * PI` in base 36 without zeros and the point. X does not
/// check it today (any non-empty value works), but sending the real one keeps
/// the request identical to the widget's.
pub fn token(id: &str) -> String {
    let Ok(n) = id.parse::<f64>() else {
        return "a".into();
    };
    let v = n / 1e15 * std::f64::consts::PI;
    let ip = v.trunc();
    let mut frac = v - ip;
    let mut s = base36(ip.max(0.0) as u64);
    s.push('.');
    for _ in 0..11 {
        if frac <= 0.0 {
            break;
        }
        frac *= 36.0;
        let d = frac.trunc();
        s.push(char::from_digit(d as u32, 36).unwrap_or('0'));
        frac -= d;
    }
    s.retain(|c| c != '0' && c != '.');
    if s.is_empty() { "a".into() } else { s }
}

/// Most entries the cache keeps.
const CACHE_MAX: usize = 2000;
const MAX_BODY: u64 = 4 << 20;
const LOOKUP_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";

struct Cached {
    result: Result<Arc<Tweet>, TweetError>,
    at: Instant,
}

/// Looks posts up, keeping recent answers for a few minutes (the same post is
/// fetched again when its video is rendered). Only found and definitively
/// missing posts are cached, never transport failures.
pub struct Client {
    /// The syndication endpoint
    /// (`https://cdn.syndication.twimg.com/tweet-result`).
    pub endpoint: String,
    /// How long an answer stays valid.
    pub ttl: Duration,
    cache: Mutex<HashMap<String, Cached>>,
}

impl Default for Client {
    fn default() -> Self {
        Client::new()
    }
}

impl Client {
    /// A client for the public endpoint with a five minute cache.
    pub fn new() -> Client {
        Client {
            endpoint: "https://cdn.syndication.twimg.com/tweet-result".into(),
            ttl: Duration::from_secs(5 * 60),
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cached>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the post with this id.
    pub fn get(&self, id: &str) -> Result<Arc<Tweet>, TweetError> {
        if let Some(e) = self.lock().get(id)
            && e.at.elapsed() < self.ttl
        {
            return e.result.clone();
        }
        let result = self.fetch(id).map(Arc::new);
        if matches!(
            result,
            Ok(_) | Err(TweetError::NotFound | TweetError::Unavailable)
        ) {
            self.store(id, result.clone());
        }
        result
    }

    fn store(&self, id: &str, result: Result<Arc<Tweet>, TweetError>) {
        let mut cache = self.lock();
        if cache.len() >= CACHE_MAX {
            let ttl = self.ttl;
            cache.retain(|_, e| e.at.elapsed() < ttl);
            if cache.len() >= CACHE_MAX
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, e)| e.at)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            id.to_string(),
            Cached {
                result,
                at: Instant::now(),
            },
        );
    }

    fn fetch(&self, id: &str) -> Result<Tweet, TweetError> {
        let q = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("id", id)
            .append_pair("lang", "en")
            .append_pair("token", &token(id))
            .finish();
        let mut h = Headers::new();
        h.user_agent = LOOKUP_UA.into();
        h.set("Accept", "application/json");
        match net::get_bytes(&format!("{}?{q}", self.endpoint), &h, MAX_BODY) {
            Ok((body, _)) => parse(&body),
            Err(e) if e.http_status() == Some(404) => Err(TweetError::NotFound),
            Err(e) => match e.http_status() {
                Some(s) => Err(TweetError::Upstream(format!("HTTP {s}"))),
                None => Err(TweetError::Upstream(e.to_string())),
            },
        }
    }
}

// ---- syndication JSON

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawEntities {
    #[serde(deserialize_with = "nz")]
    hashtags: Vec<RawEntity>,
    #[serde(deserialize_with = "nz")]
    user_mentions: Vec<RawEntity>,
    #[serde(deserialize_with = "nz")]
    symbols: Vec<RawEntity>,
    #[serde(deserialize_with = "nz")]
    urls: Vec<RawEntity>,
    #[serde(deserialize_with = "nz")]
    media: Vec<RawEntity>,
}

#[derive(Default, Deserialize, Clone)]
#[serde(default)]
struct RawEntity {
    #[serde(deserialize_with = "nz")]
    indices: [i64; 2],
    #[serde(deserialize_with = "nz")]
    display_url: String,
    #[serde(deserialize_with = "nz")]
    url: String,
    #[serde(deserialize_with = "nz")]
    expanded_url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawBadge {
    #[serde(deserialize_with = "nz")]
    url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawLabel {
    badge: Option<RawBadge>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawUser {
    #[serde(deserialize_with = "nz")]
    name: String,
    #[serde(deserialize_with = "nz")]
    screen_name: String,
    #[serde(rename = "profile_image_url_https", deserialize_with = "nz")]
    avatar: String,
    #[serde(rename = "profile_image_shape", deserialize_with = "nz")]
    shape: String,
    #[serde(deserialize_with = "nz")]
    verified: bool,
    #[serde(deserialize_with = "nz")]
    verified_type: String,
    #[serde(deserialize_with = "nz")]
    is_blue_verified: bool,
    #[serde(rename = "highlighted_label")]
    label: Option<RawLabel>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawSize {
    #[serde(deserialize_with = "nz")]
    width: i64,
    #[serde(deserialize_with = "nz")]
    height: i64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawVariant {
    #[serde(deserialize_with = "nz")]
    bitrate: i64,
    #[serde(deserialize_with = "nz")]
    content_type: String,
    #[serde(deserialize_with = "nz")]
    url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawVideoInfo {
    #[serde(rename = "duration_millis", deserialize_with = "nz")]
    duration_ms: i64,
    #[serde(deserialize_with = "nz")]
    variants: Vec<RawVariant>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawMedia {
    /// `photo`, `video` or `animated_gif`.
    #[serde(rename = "type", deserialize_with = "nz")]
    kind: String,
    /// The t.co link X appends to the text.
    #[serde(deserialize_with = "nz")]
    url: String,
    #[serde(rename = "media_url_https", deserialize_with = "nz")]
    media_url: String,
    #[serde(rename = "original_info", deserialize_with = "nz")]
    original: RawSize,
    video_info: Option<RawVideoInfo>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawImage {
    #[serde(deserialize_with = "nz")]
    url: String,
    #[serde(deserialize_with = "nz")]
    width: i64,
    #[serde(deserialize_with = "nz")]
    height: i64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawBinding {
    #[serde(deserialize_with = "nz")]
    string_value: String,
    image_value: Option<RawImage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawCard {
    #[serde(deserialize_with = "nz")]
    name: String,
    binding_values: Option<HashMap<String, RawBinding>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawTweet {
    #[serde(rename = "__typename", deserialize_with = "nz")]
    typename: String,
    #[serde(deserialize_with = "nz")]
    id_str: String,
    #[serde(deserialize_with = "nz")]
    text: String,
    #[serde(deserialize_with = "nz")]
    lang: String,
    #[serde(deserialize_with = "nz")]
    created_at: Timestamp,
    /// `None`: no range sent, the whole text shows.
    display_text_range: Option<[i64; 2]>,
    #[serde(deserialize_with = "nz")]
    entities: RawEntities,
    #[serde(deserialize_with = "nz")]
    user: RawUser,
    #[serde(deserialize_with = "nz")]
    favorite_count: i64,
    #[serde(deserialize_with = "nz")]
    conversation_count: i64,
    #[serde(rename = "isEdited", deserialize_with = "nz")]
    is_edited: bool,
    #[serde(deserialize_with = "nz")]
    possibly_sensitive: bool,
    #[serde(rename = "mediaDetails", deserialize_with = "nz")]
    media_details: Vec<RawMedia>,
    quoted_tweet: Option<Box<RawTweet>>,
    tombstone: Option<serde_json::Value>,
    card: Option<RawCard>,
}

/// Turns a syndication answer into a [`Tweet`].
pub fn parse(body: &[u8]) -> Result<Tweet, TweetError> {
    let r: RawTweet =
        serde_json::from_slice(body).map_err(|e| TweetError::Upstream(e.to_string()))?;
    if r.typename == "TweetTombstone" || r.tombstone.is_some() {
        return Err(TweetError::Unavailable);
    }
    if r.id_str.is_empty() {
        // An empty object: the id exists nowhere (or never did).
        return Err(TweetError::NotFound);
    }
    let mut t = convert(&r);
    if let Some(q) = &r.quoted_tweet
        && !q.id_str.is_empty()
    {
        t.quoted = Some(Box::new(convert(q)));
    }
    Ok(t)
}

fn convert(r: &RawTweet) -> Tweet {
    let u = &r.user;
    let mut t = Tweet {
        id: r.id_str.clone(),
        url: format!("https://x.com/{}/status/{}", u.screen_name, r.id_str),
        created_at: r.created_at,
        lang: r.lang.clone(),
        likes: r.favorite_count,
        replies: r.conversation_count,
        edited: r.is_edited,
        sensitive: r.possibly_sensitive,
        author: Author {
            name: u.name.clone(),
            handle: u.screen_name.clone(),
            // _normal is 48 px; the 400x400 size stays sharp at 3x export.
            avatar: u.avatar.replacen("_normal.", "_400x400.", 1),
            square_avatar: u.shape == "Square",
            ..Author::default()
        },
        ..Tweet::default()
    };
    t.author.verified = if u.verified_type == "Business" {
        "business".into()
    } else if u.verified_type == "Government" {
        "government".into()
    } else if u.is_blue_verified || u.verified {
        "blue".into()
    } else {
        String::new()
    };
    if let Some(b) = u.label.as_ref().and_then(|l| l.badge.as_ref()) {
        t.author.affiliate = b.url.clone();
    }
    t.segments = segments(r);
    t.media = r.media_details.iter().map(convert_media).collect();
    if t.media.is_empty() {
        t.card = convert_card(r);
    }
    t
}

static VID_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/([0-9]{2,5})x([0-9]{2,5})/").expect("regex"));

fn convert_media(m: &RawMedia) -> Media {
    let mut out = Media {
        kind: "photo".into(),
        url: m.media_url.clone(),
        width: m.original.width,
        height: m.original.height,
        ..Media::default()
    };
    let Some(info) = &m.video_info else {
        return out;
    };
    if m.kind == "photo" {
        return out;
    }
    out.kind = if m.kind == "animated_gif" {
        "gif".into()
    } else {
        "video".into()
    };
    out.duration_ms = info.duration_ms;
    for v in info
        .variants
        .iter()
        .filter(|v| v.content_type == "video/mp4")
    {
        let mut vv = Variant {
            url: v.url.clone(),
            bitrate: v.bitrate,
            ..Variant::default()
        };
        if let Some(c) = VID_SIZE.captures(&v.url) {
            vv.width = c[1].parse().unwrap_or(0);
            vv.height = c[2].parse().unwrap_or(0);
        }
        out.variants.push(vv);
    }
    out.variants.sort_by_key(|v| v.bitrate);
    out
}

fn convert_card(r: &RawTweet) -> Option<Card> {
    let rc = r.card.as_ref()?;
    let b = rc.binding_values.as_ref()?;
    let str_of = |k: &str| b.get(k).map(|v| v.string_value.clone()).unwrap_or_default();
    let mut c = Card {
        large: rc.name.contains("large_image"),
        title: str_of("title"),
        description: str_of("description"),
        domain: str_of("vanity_url"),
        ..Card::default()
    };
    if c.domain.is_empty() {
        c.domain = str_of("domain");
    }
    if c.title.is_empty() {
        return None; // players, polls and app cards: not drawn
    }
    let keys: &[&str] = if c.large {
        &[
            "summary_photo_image_large",
            "photo_image_full_size_large",
            "thumbnail_image_large",
            "summary_photo_image",
        ]
    } else {
        &[
            "thumbnail_image_large",
            "thumbnail_image",
            "summary_photo_image",
        ]
    };
    for k in keys {
        if let Some(iv) = b.get(*k).and_then(|v| v.image_value.as_ref())
            && !iv.url.is_empty()
        {
            c.image = iv.url.clone();
            c.image_width = iv.width;
            c.image_height = iv.height;
            break;
        }
    }
    Some(c)
}

/// A link to a post's photo or video page: the attached media itself.
static MEDIA_PAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/status/[0-9]+/(?:video|photo)/[0-9]+/?$").expect("regex"));
/// A bare t.co link closing the text (nothing else follows it).
static TRAILING_TCO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t\n\f\r]*https://t\.co/[A-Za-z0-9]+[ \t\n\f\r]*$").expect("regex")
});
/// Any t.co link in the text.
static ANY_TCO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://t\.co/[A-Za-z0-9]+").expect("regex"));

/// The set of t.co links that stand for the post's media.
fn media_links(r: &RawTweet) -> HashSet<&str> {
    let ents = r.entities.media.iter().map(|e| e.url.as_str());
    let details = r.media_details.iter().map(|m| m.url.as_str());
    ents.chain(details).filter(|u| !u.is_empty()).collect()
}

/// Moves the end of the visible range off the middle of an entity or link.
/// X sometimes sends a `display_text_range` that stops a character or two
/// inside the media link that follows the text, which would leave a stray
/// "h" (the start of `https://t.co/...`) at the end of the post. A cut media
/// link is dropped whole; any other cut entity is kept whole.
fn snap_end(r: &RawTweet, text: &str, len: i64, start: i64, mut end: i64) -> i64 {
    let cuts = |e: &RawEntity, end: i64| e.indices[0] < end && end < e.indices[1];
    let e = &r.entities;
    for list in [&e.hashtags, &e.user_mentions, &e.symbols, &e.urls] {
        for ent in list {
            if cuts(ent, end) && ent.indices[0] >= start {
                end = ent.indices[1].min(len);
            }
        }
    }
    for ent in &e.media {
        if cuts(ent, end) {
            end = ent.indices[0].max(start);
        }
    }
    // A link with no entity of its own (still a media or quote link).
    for m in ANY_TCO.find_iter(text) {
        let a = text[..m.start()].chars().count() as i64;
        let b = a + m.as_str().chars().count() as i64;
        if a < end && end < b {
            end = a.max(start);
        }
    }
    end
}

/// Decodes the HTML entities X leaves in the text: the common named ones and
/// numeric references (decimal and hexadecimal).
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let decoded = rest.find(';').filter(|&j| j <= 12).and_then(|j| {
            let name = &rest[1..j];
            let ch = if let Some(num) = name.strip_prefix('#') {
                let code = match num.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => num.parse::<u32>().ok()?,
                };
                char::from_u32(code)
                    .filter(|&c| c != '\0')
                    .unwrap_or('\u{FFFD}')
            } else {
                match name {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{A0}',
                    "copy" => '\u{A9}',
                    "reg" => '\u{AE}',
                    "hellip" => '\u{2026}',
                    "ndash" => '\u{2013}',
                    "mdash" => '\u{2014}',
                    "lsquo" => '\u{2018}',
                    "rsquo" => '\u{2019}',
                    "ldquo" => '\u{201C}',
                    "rdquo" => '\u{201D}',
                    "laquo" => '\u{AB}',
                    "raquo" => '\u{BB}',
                    "euro" => '\u{20AC}',
                    _ => return None,
                }
            };
            Some((ch, j + 1))
        });
        match decoded {
            Some((ch, used)) => {
                out.push(ch);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

struct Ent {
    a: i64,
    b: i64,
    kind: &'static str,
    text: String,
}

/// Splits the visible part of the text into plain runs and entities.
/// Entity indices count code points of the HTML-escaped text, so the text is
/// sliced first and unescaped per run. Media links (t.co to the attached
/// photo or video) are outside `display_text_range` and dropped with it; a
/// trailing link to the quoted post is dropped too, the quote is drawn.
fn segments(r: &RawTweet) -> Vec<Segment> {
    let runes: Vec<char> = r.text.chars().collect();
    let len = runes.len() as i64;
    let (mut start, mut end) = (0, len);
    if let Some(rg) = r.display_text_range {
        // [0, 0] is a post with no visible text (only media or a quote).
        start = rg[0].max(0);
        end = rg[1].min(len);
    }
    end = snap_end(r, &r.text, len, start, end);
    if start >= end {
        return Vec::new();
    }
    let slice = |a: i64, b: i64| -> String { runes[a as usize..b as usize].iter().collect() };

    let mut ents: Vec<Ent> = Vec::new();
    let inside =
        |e: &RawEntity| e.indices[0] >= start && e.indices[1] <= end && e.indices[0] < e.indices[1];
    let mut add = |list: &[&RawEntity], kind: &'static str, text: &dyn Fn(&RawEntity) -> String| {
        for e in list.iter().filter(|e| inside(e)) {
            ents.push(Ent {
                a: e.indices[0],
                b: e.indices[1],
                kind,
                text: text(e),
            });
        }
    };
    let none = |_: &RawEntity| String::new();
    add(
        &r.entities.hashtags.iter().collect::<Vec<_>>(),
        "hashtag",
        &none,
    );
    add(
        &r.entities.user_mentions.iter().collect::<Vec<_>>(),
        "mention",
        &none,
    );
    add(
        &r.entities.symbols.iter().collect::<Vec<_>>(),
        "cashtag",
        &none,
    );
    // Links to attached media are not text: X hides them and shows the media.
    let media = media_links(r);
    let urls: Vec<&RawEntity> = r
        .entities
        .urls
        .iter()
        .filter(|e| {
            !media.contains(e.url.as_str())
                && (r.media_details.is_empty() || !MEDIA_PAGE.is_match(&e.expanded_url))
        })
        .collect();
    add(&urls, "url", &|e| e.display_url.clone());
    // Media entities, and the URL entities dropped as media links (they still
    // cover their span of the text, which is skipped).
    let dropped = r
        .entities
        .urls
        .iter()
        .filter(|e| !urls.iter().any(|k| k.indices == e.indices));
    for e in r.entities.media.iter().chain(dropped) {
        if inside(e) {
            ents.push(Ent {
                a: e.indices[0],
                b: e.indices[1],
                kind: "media",
                text: String::new(),
            });
        }
    }
    ents.sort_by_key(|e| e.a);

    let mut out: Vec<Segment> = Vec::new();
    let mut push = |kind: &str, s: String| {
        if s.is_empty() {
            return;
        }
        if kind == "text"
            && let Some(last) = out.last_mut()
            && last.kind == "text"
        {
            last.text.push_str(&s);
            return;
        }
        out.push(Segment::new(kind, s));
    };
    let mut pos = start;
    for e in &ents {
        if e.a < pos {
            continue; // overlapping entity
        }
        push("text", unescape(&slice(pos, e.a)));
        if e.kind == "media" {
            pos = e.b;
            continue;
        }
        let text = if e.text.is_empty() {
            unescape(&slice(e.a, e.b))
        } else {
            e.text.clone()
        };
        push(e.kind, text);
        pos = e.b;
    }
    push("text", unescape(&slice(pos, end)));

    // Media links X left in the text without an entity (a video reused from
    // another post keeps its t.co link inside display_text_range).
    for seg in out.iter_mut().filter(|s| s.kind == "text") {
        for link in &media {
            seg.text = seg.text.replace(link, "");
        }
    }
    if (!r.media_details.is_empty() || r.quoted_tweet.is_some())
        && let Some(last) = out.last_mut()
        && last.kind == "text"
    {
        last.text = TRAILING_TCO.replace_all(&last.text, "").into_owned();
    }

    // The quoted post's link closes the text; the quote box replaces it.
    if r.quoted_tweet.is_some() && out.last().is_some_and(|s| s.kind == "url") {
        out.pop();
    }
    if let Some(last) = out.last_mut()
        && last.kind == "text"
    {
        last.text = last.text.trim_end_matches([' ', '\n']).to_string();
        if last.text.is_empty() {
            out.pop();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str) -> Tweet {
        let path = format!("{}/testdata/tweet/{name}", env!("CARGO_MANIFEST_DIR"));
        let b = std::fs::read(&path).expect("fixture");
        parse(&b).expect("parse")
    }

    fn seg(kind: &str, text: &str) -> Segment {
        Segment::new(kind, text)
    }

    fn raw(text: &str, range: Option<[i64; 2]>) -> RawTweet {
        RawTweet {
            text: text.into(),
            display_text_range: range,
            ..RawTweet::default()
        }
    }

    fn ent(a: i64, b: i64) -> RawEntity {
        RawEntity {
            indices: [a, b],
            ..RawEntity::default()
        }
    }

    #[test]
    fn parse_id_accepts_links() {
        let ok = [
            (
                "https://x.com/elonmusk/status/1585341984679469056",
                "1585341984679469056",
            ),
            (
                "https://twitter.com/vercel/status/1628832338187636740?s=20&t=abc",
                "1628832338187636740",
            ),
            ("x.com/a/status/20/photo/1", "20"),
            ("https://mobile.twitter.com/i/web/status/123456", "123456"),
            ("https://fxtwitter.com/a/status/42", "42"),
            ("https://www.x.com/a/status/7", "7"),
            (" 1585341984679469056 ", "1585341984679469056"),
        ];
        for (input, want) in ok {
            assert_eq!(parse_id(input).as_deref(), Ok(want), "{input}");
        }
        for input in [
            "",
            "https://x.com/elonmusk",
            "https://evil.com/a/status/1",
            "hello",
        ] {
            assert!(parse_id(input).is_err(), "{input:?} accepted");
        }
    }

    #[test]
    fn token_matches_the_widget() {
        let t = token("1585341984679469056");
        assert!(t.len() >= 11 && t.starts_with("3uchycv2wqc"), "{t}");
        assert_eq!(token("abc"), "a");
    }

    #[test]
    fn parse_video() {
        let tw = load("video.json");
        assert_eq!(tw.author.handle, "elonmusk");
        assert_eq!(tw.author.verified, "blue");
        assert!(!tw.author.affiliate.is_empty());
        assert!(
            tw.author.avatar.ends_with("_400x400.jpg"),
            "{}",
            tw.author.avatar
        );
        assert_eq!(tw.segments.len(), 1);
        assert_eq!(
            tw.segments[0].text,
            "Entering Twitter HQ \u{2013} let that sink in!"
        );
        assert_eq!(tw.media.len(), 1);
        let m = &tw.media[0];
        assert_eq!((m.kind.as_str(), m.duration_ms), ("video", 9301));
        assert_eq!(m.variants.len(), 4);
        assert_eq!(m.variants[0].width, 480);
        assert_eq!(m.variants[3].height, 1080);
        assert_eq!(m.variant_for(600, 338).map(|v| v.width), Some(640));
        assert_eq!(m.variant_for(3000, 2000).map(|v| v.width), Some(1920));
        assert!(tw.has_video() && tw.card.is_none());
    }

    #[test]
    fn variant_for_without_variants() {
        assert!(Media::default().variant_for(10, 10).is_none());
    }

    #[test]
    fn parse_card() {
        let tw = load("card.json");
        assert_eq!(tw.author.verified, "business");
        assert!(tw.author.square_avatar);
        let last = tw.segments.last().expect("segments");
        assert_eq!(
            (last.kind.as_str(), last.text.as_str()),
            ("url", "nextjs.org/13-2")
        );
        let c = tw.card.expect("card");
        assert!(c.large && c.domain == "nextjs.org" && !c.image.is_empty());
    }

    #[test]
    fn parse_empty_and_tombstone() {
        assert_eq!(parse(b"{}").unwrap_err(), TweetError::NotFound);
        assert_eq!(
            parse(br#"{"__typename":"TweetTombstone","tombstone":{}}"#).unwrap_err(),
            TweetError::Unavailable
        );
        assert!(matches!(
            parse(b"nope").unwrap_err(),
            TweetError::Upstream(_)
        ));
    }

    #[test]
    fn segments_entities() {
        let mut r = raw(
            "hi @bob &amp; #go $TSLA https://t.co/x https://t.co/media",
            Some([0, 39]),
        );
        r.entities.user_mentions = vec![ent(3, 7)];
        r.entities.hashtags = vec![ent(14, 17)];
        r.entities.symbols = vec![ent(18, 23)];
        r.entities.urls = vec![RawEntity {
            display_url: "go.dev".into(),
            ..ent(24, 39)
        }];
        let want = vec![
            seg("text", "hi "),
            seg("mention", "@bob"),
            seg("text", " & "),
            seg("hashtag", "#go"),
            seg("text", " "),
            seg("cashtag", "$TSLA"),
            seg("text", " "),
            seg("url", "go.dev"),
        ];
        assert_eq!(segments(&r), want);
    }

    #[test]
    fn segments_drop_media_links() {
        let text = "sinto que voc\u{ea}s n\u{e3}o COMPARTILHARAM esse v\u{ed}deo o suficiente ainda https://t.co/7LuErZTltR";
        let n = text.chars().count() as i64;
        let want =
            "sinto que voc\u{ea}s n\u{e3}o COMPARTILHARAM esse v\u{ed}deo o suficiente ainda";

        // A video reused from another post: its t.co link sits inside the
        // visible range, with no entity.
        let mut r = raw(text, Some([0, n]));
        r.media_details = vec![RawMedia {
            kind: "video".into(),
            url: "https://t.co/7LuErZTltR".into(),
            ..RawMedia::default()
        }];
        let got = segments(&r);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].text, want);

        // The same link as a URL entity pointing to another post's video page.
        r.media_details = vec![RawMedia {
            kind: "video".into(),
            ..RawMedia::default()
        }];
        r.entities.urls = vec![RawEntity {
            url: "https://t.co/7LuErZTltR".into(),
            display_url: "x.com/racionaldsp/statu...".into(),
            expanded_url: "https://x.com/racionaldsp/status/2108240000022098064/video/1".into(),
            ..ent(n - 23, n)
        }];
        let got = segments(&r);
        assert!(got.len() == 1 && got[0].kind == "text", "{got:?}");

        // An ordinary link stays, with or without media.
        r.entities.urls[0].expanded_url = "https://go.dev/doc".into();
        r.entities.urls[0].display_url = "go.dev/doc".into();
        let got = segments(&r);
        assert!(
            got.len() == 2 && got[1] == seg("url", "go.dev/doc"),
            "{got:?}"
        );
        let plain = raw("read https://t.co/abc", Some([0, 21]));
        let got = segments(&plain);
        assert!(
            got.len() == 1 && got[0].text == "read https://t.co/abc",
            "{got:?}"
        );
    }

    #[test]
    fn parse_reused_video() {
        let tw = load("reused_video.json");
        let want = "Vai, Fl\u{e1}vio bolsonaro mostra pra mim o acordo que voc\u{ea} vai fazer com israel e os Estados unidos";
        assert!(
            tw.segments.len() == 1 && tw.segments[0].text == want,
            "{:?}",
            tw.segments
        );
        assert!(tw.media.len() == 1 && tw.media[0].kind == "video");
    }

    #[test]
    fn parse_no_text_quote() {
        let tw = load("no_text_quote.json");
        assert!(tw.segments.is_empty());
        let json = serde_json::to_string(&tw).expect("json");
        assert!(
            json.contains(r#""segments":[]"#),
            "segments must serialize as []"
        );
        let q = tw.quoted.as_ref().expect("quoted");
        assert_eq!(q.author.handle, "poponze");
        assert_eq!((q.segments.len(), q.media.len()), (1, 2));
        assert!(
            !q.segments[0].text.contains("t.co"),
            "{}",
            q.segments[0].text
        );
    }

    #[test]
    fn segments_range() {
        assert!(segments(&raw("hidden https://t.co/x", Some([0, 0]))).is_empty());
        let got = segments(&raw("no range sent", None));
        assert!(got.len() == 1 && got[0].text == "no range sent", "{got:?}");
    }

    #[test]
    fn parse_cut_media_link() {
        let tw = load("cut_media_link.json");
        let last = tw.segments.last().expect("segments");
        assert!(
            last.kind == "text" && last.text.ends_with("Divulga\u{e7}\u{e3}o"),
            "{last:?}"
        );
        assert!(tw.segments.iter().all(|s| !s.text.contains("t.co")));
    }

    #[test]
    fn segments_snap_end() {
        let text = |segs: Vec<Segment>| segs.into_iter().map(|s| s.text).collect::<String>();
        // The range stops inside a media link that has no entity at all.
        assert_eq!(
            text(segments(&raw("look https://t.co/abc123", Some([0, 9])))),
            "look"
        );
        // The range stops inside a hashtag: the tag is shown whole.
        let mut tag = raw("go #golang now", Some([0, 6]));
        tag.entities.hashtags = vec![ent(3, 10)];
        assert_eq!(text(segments(&tag)), "go #golang");
        // The range stops inside a real link: its display form is shown whole.
        let mut link = raw("read https://t.co/abc123", Some([0, 8]));
        link.entities.urls = vec![RawEntity {
            url: "https://t.co/abc123".into(),
            display_url: "example.com/a".into(),
            expanded_url: "https://example.com/a".into(),
            ..ent(5, 24)
        }];
        assert_eq!(text(segments(&link)), "read example.com/a");
    }

    #[test]
    fn parse_quoted_video() {
        let tw = load("quoted_video.json");
        assert!(tw.media.is_empty() && !tw.has_video());
        let q = tw.quoted.as_ref().expect("quoted");
        assert!(q.media.len() == 1 && q.media[0].kind == "video" && q.media[0].variants.len() == 3);
        let m = &q.media[0];
        assert_eq!((m.duration_ms, m.width, m.height), (21400, 720, 1280));
        assert!(q.segments.len() == 1 && q.segments[0].text == "TO MORRENDO QUE VIDEO EH ESSE");
    }

    #[test]
    fn timestamp_round_trip() {
        let t = Timestamp::parse("2022-10-26T18:45:58.000Z").expect("time");
        assert_eq!(t.unix, 1_666_809_958);
        assert_eq!(t.to_rfc3339(), "2022-10-26T18:45:58Z");
        let t = Timestamp::parse("2024-02-29T23:59:59.5+02:30").expect("time");
        assert_eq!(t.to_rfc3339(), "2024-02-29T23:59:59.5+02:30");
        assert_eq!(Timestamp::default().to_rfc3339(), "0001-01-01T00:00:00Z");
        assert!(Timestamp::parse("2023-02-29T00:00:00Z").is_none());
        assert!(Timestamp::parse("yesterday").is_none());
    }

    #[test]
    fn json_shape_matches_go() {
        let tw = load("video.json");
        let v = serde_json::to_value(&tw).expect("json");
        assert_eq!(v["createdAt"], "2022-10-26T18:45:58Z");
        assert_eq!(v["author"]["handle"], "elonmusk");
        assert_eq!(v["media"][0]["durationMs"], 9301);
        assert_eq!(v["media"][0]["type"], "video");
        assert!(v.get("card").is_none() && v.get("quoted").is_none());
        let back: Tweet = serde_json::from_value(v).expect("round trip");
        assert_eq!(back, tw);
    }

    #[test]
    fn unescape_entities() {
        assert_eq!(
            unescape("a &amp; b &lt;c&gt; &#65;&#x42; &bogus; &"),
            "a & b <c> AB &bogus; &"
        );
    }

    #[test]
    fn client_serves_cache_without_network() {
        let mut c = Client::new();
        c.endpoint = "http://127.0.0.1:1/never".into();
        let tw = Arc::new(load("video.json"));
        c.store("1", Ok(tw.clone()));
        c.store("2", Err(TweetError::NotFound));
        assert_eq!(c.get("1").expect("cached").id, tw.id);
        assert_eq!(c.get("2").unwrap_err(), TweetError::NotFound);
        // Expired entries are fetched again (and fail here: no server).
        c.ttl = Duration::ZERO;
        assert!(matches!(c.get("1"), Err(TweetError::Upstream(_))));
    }

    #[test]
    fn cache_is_bounded() {
        let c = Client::new();
        for i in 0..CACHE_MAX + 50 {
            c.store(&i.to_string(), Err(TweetError::NotFound));
        }
        assert!(c.lock().len() <= CACHE_MAX);
    }
}
