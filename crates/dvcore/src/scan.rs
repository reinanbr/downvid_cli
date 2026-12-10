//! Generic page scan: finds MP4/HLS videos in a web page's HTML (tags,
//! metadata, JSON-LD, URLs inside scripts, iframes one level deep) and
//! resolves them into download options.
//!
//! Port of the Go cores' `scan` package. The static half runs here; the
//! Android app's hidden-WebView sniffer passes the URLs it observes as extra
//! [`Candidate`]s (see [`Request::candidates`] and [`looks_like_media`]).
//!
//! ```no_run
//! use dvcore::{CancelToken, scan};
//!
//! let req = scan::Request::new("https://example.com/video-page");
//! let res = scan::extract(&req, &CancelToken::new())?;
//! for o in &res.options {
//!     println!("{} {}", o.label, o.url);
//! }
//! # Ok::<(), dvcore::Error>(())
//! ```

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::cancel::CancelToken;
use crate::error::{Error, Result, bail};
use crate::hls;
use crate::model::{ExtractResult, Kind, MediaOption, Skipped, de_null_string};
use crate::net::{self, Headers};

const MEDIA_EXT: &str = "m3u8|mp4|m4v|mov";
/// Time budget of one [`extract`] call.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(25);
/// Candidates resolved at the same time.
const PROBE_WORKERS: usize = 6;
const MAX_IFRAMES: usize = 6;
const MAX_CANDIDATES: usize = 40;
const MAX_DOCUMENT_SIZE: u64 = 8 << 20;
const MAX_PLAYLIST_SIZE: u64 = 16 << 20;
/// Smaller files are previews or fragments: marked [`MediaOption::small`].
pub const MIN_VIDEO_SIZE: u64 = 1 << 20;
/// Smaller "videos" are refused outright.
const MIN_FILE_SIZE: u64 = 32 << 10;

/// A URL that may point to a video.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Candidate {
    /// The media URL.
    #[serde(deserialize_with = "de_null_string")]
    pub url: String,
    /// Where it was found: `html`, `meta`, `jsonld`, `iframe`, `webview` or
    /// `direct`.
    #[serde(deserialize_with = "de_null_string")]
    pub source: String,
    /// Detail of the source (tag or meta name), for logs.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "de_null_string"
    )]
    pub hint: String,
    /// Referer that replaces the page URL (media inside an iframe usually
    /// checks the iframe).
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "de_null_string"
    )]
    pub referer: String,
    /// Cookies for the media host (from the WebView).
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "de_null_string"
    )]
    pub cookie: String,
}

impl Candidate {
    /// A candidate found in `source`.
    pub fn new(url: impl Into<String>, source: &str) -> Self {
        Candidate {
            url: url.into(),
            source: source.into(),
            ..Default::default()
        }
    }
}

/// What static HTML analysis yields.
#[derive(Debug, Clone, Default)]
pub struct PageInfo {
    /// `og:title`, `twitter:title` or `<title>`.
    pub title: String,
    /// `og:image` and similar, absolute.
    pub thumbnail: String,
    /// Media URLs, deduplicated, in document order.
    pub candidates: Vec<Candidate>,
    /// Absolute iframe URLs (scanned one level deep by [`extract`]).
    pub iframes: Vec<String>,
}

/// The input of [`extract`] (the Android API's `probe` JSON).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Request {
    /// The page (or direct media URL) to scan.
    #[serde(deserialize_with = "de_null_string")]
    pub page_url: String,
    /// Extra URLs to resolve (the WebView sniffer's).
    #[serde(deserialize_with = "de_null_candidates")]
    pub candidates: Vec<Candidate>,
    /// Request headers; the Referer defaults to the page URL.
    pub headers: Headers,
    /// Only resolve `candidates`; do not fetch the page.
    pub skip_page: bool,
}

fn de_null_candidates<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<Candidate>, D::Error> {
    Ok(Option::<Vec<Candidate>>::deserialize(d)?.unwrap_or_default())
}

impl Request {
    /// Scans `page_url` with default headers.
    pub fn new(page_url: impl Into<String>) -> Self {
        Request {
            page_url: page_url.into(),
            ..Default::default()
        }
    }
}

static ABS_MEDIA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)https?://[^\s"'<>()\\{{}}|^`]+?\.(?:{MEDIA_EXT})(?:[?#][^\s"'<>()\\{{}}|^`]*)?"#
    ))
    .expect("regex")
});
static REL_MEDIA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)["']((?:/|\./|\.\./)[^"'\s<>]+?\.(?:{MEDIA_EXT})(?:\?[^"'\s<>]*)?)["']"#
    ))
    .expect("regex")
});
static ENC_MEDIA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)https?%3A%2F%2F[^\s"'<>&]+?(?:\.|%2E)(?:{MEDIA_EXT})[^\s"'<>&]*"#
    ))
    .expect("regex")
});
static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(video|source|meta|iframe|embed|link)\b([^>]*)>").expect("regex")
});
static ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*("([^"]*)"|'([^']*)'|([^\s"'>]+))"#)
        .expect("regex")
});
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("regex"));
static JSONLD_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)"(?:contentUrl|embedUrl)"\s*:\s*"([^"]+)""#).expect("regex")
});
static EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\.({MEDIA_EXT})$")).expect("regex"));
static ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(#[0-9]+|#[xX][0-9a-fA-F]+|[a-zA-Z]+);").expect("regex"));

/// Decodes the HTML entities that show up in URLs and titles.
pub fn unescape_html(s: &str) -> String {
    ENTITY
        .replace_all(s, |c: &regex::Captures| {
            let e = &c[1];
            let ch = if let Some(hex) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = e.strip_prefix('#') {
                dec.parse().ok().and_then(char::from_u32)
            } else {
                match e {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ => None,
                }
            };
            ch.map_or_else(|| c[0].to_string(), |ch| ch.to_string())
        })
        .into_owned()
}

/// Undoes the escapes in which URLs hide inside scripts and JSON.
fn unescape_js(s: &str) -> String {
    let mut s = s.to_string();
    for (from, to) in [
        (r"\/", "/"),
        (r"/", "/"),
        (r"/", "/"),
        (r"&", "&"),
        (r"=", "="),
        (r"=", "="),
        (r"\x2F", "/"),
        (r"\x2f", "/"),
        ("&amp;", "&"),
        ("&#x2F;", "/"),
        ("&#47;", "/"),
    ] {
        s = s.replace(from, to);
    }
    s
}

fn trim_trailing(s: &str) -> &str {
    s.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '\'', '"', '\\'])
}

fn has_media_ext(u: &str) -> bool {
    Url::parse(u).is_ok_and(|p| EXT.is_match(p.path()))
}

/// The filter for URLs observed by the WebView sniffer.
pub fn looks_like_media(u: &str) -> bool {
    let l = u.to_lowercase();
    has_media_ext(u)
        || l.contains(".m3u8")
        || l.contains("mpegurl")
        || l.contains("/manifest/hls")
        || l.contains("format=m3u8")
}

fn parse_attrs(s: &str) -> HashMap<String, String> {
    ATTR.captures_iter(s)
        .map(|m| {
            let v = m
                .get(3)
                .or(m.get(4))
                .or(m.get(5))
                .map_or("", |x| x.as_str());
            (m[1].to_lowercase(), v.to_string())
        })
        .collect()
}

/// Scans an HTML document. `base` resolves relative URLs.
pub fn extract_page(doc: &str, base: &Url) -> PageInfo {
    let mut info = PageInfo::default();
    let mut seen = HashSet::new();
    let mut add = |raw: &str, source: &str, hint: &str, info: &mut PageInfo| {
        let raw = unescape_html(raw.trim());
        if raw.is_empty() || raw.starts_with("blob:") || raw.starts_with("data:") {
            return;
        }
        let Ok(mut u) = base.join(&raw) else { return };
        if u.scheme() != "http" && u.scheme() != "https" {
            return;
        }
        u.set_fragment(None);
        let s = u.to_string();
        if seen.insert(s.clone()) {
            info.candidates.push(Candidate {
                url: s,
                source: source.into(),
                hint: hint.into(),
                ..Default::default()
            });
        }
    };

    // 1. Structural tags: <video src>, <source src>, og:video, iframes.
    for m in TAG.captures_iter(doc) {
        let tag = m[1].to_lowercase();
        let a = parse_attrs(&m[2]);
        let get = |k: &str| a.get(k).map(String::as_str).unwrap_or("");
        match tag.as_str() {
            "video" | "source" | "embed" => {
                for k in ["src", "data-src", "data-video-src", "data-hls", "data-mp4"] {
                    if !get(k).is_empty() {
                        add(get(k), "html", &tag, &mut info);
                    }
                }
            }
            "meta" => {
                let key =
                    format!("{}{}{}", get("property"), get("name"), get("itemprop")).to_lowercase();
                let val = get("content");
                match key.as_str() {
                    "og:video"
                    | "og:video:url"
                    | "og:video:secure_url"
                    | "twitter:player:stream"
                    | "contenturl" => add(val, "meta", &key, &mut info),
                    "og:title" | "twitter:title" if info.title.is_empty() => {
                        info.title = unescape_html(val);
                    }
                    "og:image"
                    | "og:image:url"
                    | "og:image:secure_url"
                    | "twitter:image"
                    | "thumbnailurl"
                        if info.thumbnail.is_empty() =>
                    {
                        if let Ok(u) = base.join(&unescape_html(val)) {
                            info.thumbnail = u.to_string();
                        }
                    }
                    _ => {}
                }
            }
            "iframe" => {
                let src = if get("src").is_empty() {
                    get("data-src")
                } else {
                    get("src")
                };
                if !src.is_empty()
                    && let Ok(u) = base.join(&unescape_html(src))
                    && (u.scheme() == "http" || u.scheme() == "https")
                {
                    info.iframes.push(u.to_string());
                }
            }
            "link"
                if get("rel").eq_ignore_ascii_case("preload")
                    && get("as").eq_ignore_ascii_case("video") =>
            {
                add(get("href"), "html", "preload", &mut info);
            }
            _ => {}
        }
    }
    if info.title.is_empty()
        && let Some(m) = TITLE.captures(doc)
    {
        info.title = unescape_html(m[1].trim());
    }

    // 2. URLs embedded anywhere (scripts, JSON state, data attributes).
    let flat = unescape_js(doc);
    for m in JSONLD_URL.captures_iter(&flat) {
        if has_media_ext(&m[1]) {
            add(&m[1], "jsonld", "", &mut info);
        }
    }
    for m in ABS_MEDIA.find_iter(&flat) {
        add(trim_trailing(m.as_str()), "html", "", &mut info);
    }
    for m in REL_MEDIA.captures_iter(&flat) {
        add(&m[1], "html", "", &mut info);
    }
    for m in ENC_MEDIA.find_iter(&flat) {
        let d: String = url::form_urlencoded::parse(format!("x={}", m.as_str()).as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        if !d.is_empty() {
            add(trim_trailing(&d), "html", "encoded", &mut info);
        }
    }
    info
}

/// Ad, analytics and social iframes never hold the page's video.
fn skip_iframe(u: &str) -> bool {
    let l = u.to_lowercase();
    [
        "doubleclick",
        "googlesyndication",
        "googletagmanager",
        "facebook.com/plugins",
        "platform.twitter",
        "recaptcha",
        "disqus",
        "/ads",
        "adservice",
    ]
    .iter()
    .any(|s| l.contains(s))
}

fn is_media_type(ct: &str) -> bool {
    ct.starts_with("video/") || ct.contains("mpegurl")
}

/// A fetched page: document, final URL and content type. Media responses
/// are not read.
struct Doc {
    body: String,
    final_url: String,
    content_type: String,
}

fn fetch_doc(url: &str, h: &Headers) -> Result<Doc> {
    use ureq::ResponseExt;
    let mut h = h.clone();
    h.set(
        "Accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    );
    let mut resp = net::get(url, &h)?;
    let final_url = resp.get_uri().to_string();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if is_media_type(&content_type) {
        return Ok(Doc {
            body: String::new(),
            final_url,
            content_type,
        });
    }
    let body = net::read_body(&mut resp, MAX_DOCUMENT_SIZE, url)?;
    Ok(Doc {
        body: String::from_utf8_lossy(&body).into_owned(),
        final_url,
        content_type,
    })
}

/// Scans the page (unless [`Request::skip_page`]) and resolves every
/// candidate into options, at most [`PROBE_TIMEOUT`] in total.
///
/// Candidates that are not videos land in [`ExtractResult::skipped`] with
/// the reason. Options smaller than [`MIN_VIDEO_SIZE`] are kept but marked
/// [`MediaOption::small`]; [`hide_small`] drops them. Fails only when the
/// page cannot be fetched and there are no extra candidates.
pub fn extract(req: &Request, cancel: &CancelToken) -> Result<ExtractResult> {
    cancel.check()?;
    let cancel = cancel.child_with_timeout(PROBE_TIMEOUT);
    let mut res = ExtractResult {
        page_url: req.page_url.clone(),
        ..Default::default()
    };
    let mut h = req.headers.clone();
    if h.referer.is_empty() {
        h.referer = req.page_url.clone();
    }
    let mut cands = Vec::new();
    if !req.skip_page && !req.page_url.is_empty() {
        match scan_page(&req.page_url, &req.headers, &cancel) {
            Ok((found, title, thumb)) => {
                res.title = title;
                res.thumbnail = thumb;
                cands = found;
            }
            Err(e) if req.candidates.is_empty() || matches!(e, Error::Canceled(_)) => {
                return Err(e);
            }
            Err(_) => {}
        }
    }
    cands.extend(req.candidates.iter().cloned());
    let mut seen = HashSet::new();
    cands.retain(|c| seen.insert(c.url.clone()));
    cands.truncate(MAX_CANDIDATES);
    cancel.check()?;

    let results = resolve_all(&cands, &h, &cancel);
    cancel.check()?;

    // A media playlist that is also a variant of a master already listed
    // would show twice; keep the master's entry (it has resolution info).
    let variants: HashSet<&str> = results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .flatten()
        .filter(|o| o.kind == Kind::Hls && o.group != o.url)
        .map(|o| o.url.as_str())
        .collect();
    for (c, r) in cands.iter().zip(&results) {
        match r {
            Err(e) => res.skipped.push(Skipped {
                url: c.url.clone(),
                reason: e.to_string(),
            }),
            Ok(opts) => {
                for o in opts {
                    if o.kind == Kind::Hls && o.group == o.url && variants.contains(o.url.as_str())
                    {
                        continue;
                    }
                    res.options.push(o.clone());
                }
            }
        }
    }
    for (i, o) in res.options.iter_mut().enumerate() {
        o.id = format!("o{i}");
    }
    Ok(res)
}

/// Resolves candidates on [`PROBE_WORKERS`] threads, keeping their order.
fn resolve_all(
    cands: &[Candidate],
    h: &Headers,
    cancel: &CancelToken,
) -> Vec<Result<Vec<MediaOption>>> {
    let slots: Vec<Mutex<Option<Result<Vec<MediaOption>>>>> =
        cands.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..PROBE_WORKERS.min(cands.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(c) = cands.get(i) else { break };
                    let r = cancel.check().and_then(|()| {
                        let mut ch = h.clone();
                        if !c.referer.is_empty() {
                            ch.referer = c.referer.clone();
                        }
                        if !c.cookie.is_empty() {
                            ch.cookie = c.cookie.clone();
                        }
                        let mut opts = resolve(c, &ch)?;
                        for o in &mut opts {
                            o.referer = (!ch.referer.is_empty()).then(|| ch.referer.clone());
                            o.cookie = (!ch.cookie.is_empty()).then(|| ch.cookie.clone());
                            o.headers
                                .extend(ch.extra.iter().map(|(k, v)| (k.clone(), v.clone())));
                            if !ch.user_agent.is_empty() {
                                o.headers.insert("User-Agent".into(), ch.user_agent.clone());
                            }
                        }
                        Ok(opts)
                    });
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|m| {
            m.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or(Err(Error::Canceled(crate::CancelReason::Canceled)))
        })
        .collect()
}

/// Fetches the page; a URL that is itself media is the only candidate.
/// Iframes are scanned one level deep, in parallel.
fn scan_page(
    page_url: &str,
    h: &Headers,
    cancel: &CancelToken,
) -> Result<(Vec<Candidate>, String, String)> {
    let doc = fetch_doc(page_url, h)?;
    if is_media_type(&doc.content_type) || has_media_ext(&doc.final_url) {
        return Ok((
            vec![Candidate::new(doc.final_url, "direct")],
            String::new(),
            String::new(),
        ));
    }
    cancel.check()?;
    let base =
        Url::parse(&doc.final_url).map_err(|e| Error::Invalid(format!("bad page URL: {e}")))?;
    let info = extract_page(&doc.body, &base);
    let mut cands = info.candidates;
    let iframes: Vec<&String> = info
        .iframes
        .iter()
        .take(MAX_IFRAMES)
        .filter(|f| !skip_iframe(f))
        .collect();
    let found: Vec<Vec<Candidate>> = std::thread::scope(|s| {
        let hs: Vec<_> = iframes
            .iter()
            .map(|f| {
                let ih = h.clone().with_referer(doc.final_url.clone());
                s.spawn(move || {
                    if cancel.is_canceled() {
                        return Vec::new();
                    }
                    let Ok(d) = fetch_doc(f, &ih) else {
                        return Vec::new();
                    };
                    if is_media_type(&d.content_type) {
                        return vec![Candidate::new(d.final_url, "iframe")];
                    }
                    let Ok(ib) = Url::parse(&d.final_url) else {
                        return Vec::new();
                    };
                    extract_page(&d.body, &ib)
                        .candidates
                        .into_iter()
                        .map(|c| Candidate {
                            source: "iframe".into(),
                            // Media inside an iframe usually checks the iframe as Referer.
                            referer: d.final_url.clone(),
                            ..c
                        })
                        .collect()
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    cands.extend(found.into_iter().flatten());
    Ok((cands, info.title, info.thumbnail))
}

/// Containers that are already MP4 (ISO BMFF) and can be saved as `.mp4`.
fn is_mp4_type(ct: &str) -> bool {
    matches!(
        ct,
        "video/mp4" | "video/quicktime" | "video/x-m4v" | "video/iso.segment" | "application/mp4"
    )
}

/// Servers that do not label the content: trusted only with an MP4 extension.
fn is_generic_type(ct: &str) -> bool {
    matches!(
        ct,
        "" | "application/octet-stream"
            | "binary/octet-stream"
            | "application/force-download"
            | "application/download"
    )
}

fn shorten(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n - 1).collect();
    out.push('\u{2026}');
    out
}

/// Turns a candidate into options: HLS playlists expand into their
/// variants, direct files are checked for type and size.
fn resolve(c: &Candidate, h: &Headers) -> Result<Vec<MediaOption>> {
    let parsed = Url::parse(&c.url).map_err(|e| Error::Invalid(format!("bad URL: {e}")))?;
    let name = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("")
        .to_string();
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    if ext == "m3u8" || c.url.to_lowercase().contains("m3u8") {
        return resolve_hls(c, h);
    }
    let info = net::probe(&c.url, h)?;
    let ct = info.content_type.as_str();
    if ct.contains("mpegurl") {
        return resolve_hls(c, h);
    }
    if ct.starts_with("text/html") {
        bail!("it is a web page, not a video");
    }
    let mp4_ext = matches!(ext.as_str(), "mp4" | "m4v" | "mov");
    let incompatible = matches!(
        ext.as_str(),
        "webm" | "ogg" | "ogv" | "flv" | "mkv" | "avi" | "wmv"
    );
    if !is_mp4_type(ct) {
        if ct.starts_with("video/") || ct.starts_with("audio/") || incompatible {
            let what = if ct.is_empty() {
                format!(".{ext}")
            } else {
                ct.to_string()
            };
            bail!("format {what} cannot be saved as MP4 without re-encoding");
        }
        if !(is_generic_type(ct) && mp4_ext) {
            bail!(
                "not an MP4 video ({})",
                if ct.is_empty() { "unknown type" } else { ct }
            );
        }
    }
    if let Some(s) = info.size
        && s < MIN_FILE_SIZE
    {
        bail!("file too small ({s} bytes)");
    }
    let mut o = MediaOption::new(Kind::Mp4, info.final_url);
    o.label = if ext == "mov" {
        "MOV\u{2192}MP4".into()
    } else {
        "MP4".into()
    };
    if !name.is_empty() {
        o.label.push_str(" \u{b7} ");
        o.label.push_str(&shorten(&name, 40));
    }
    o.size = info.size;
    o.size_exact = info.size.is_some();
    o.source = c.source.clone();
    o.group = c.url.clone();
    // Previews of related videos and HLS fragments served as .mp4 are tiny;
    // apps hide them when the page has a real video.
    o.small = info.size.is_some_and(|s| s < MIN_VIDEO_SIZE);
    Ok(vec![o])
}

fn fetch_playlist(url: &str, h: &Headers) -> Result<hls::Playlist> {
    let (b, final_url) = net::get_bytes(url, h, MAX_PLAYLIST_SIZE)?;
    hls::parse(&String::from_utf8_lossy(&b), &final_url)
}

/// Refuses DRM: only clear and AES-128 segments can be downloaded.
fn check_keys(pl: &hls::Playlist) -> Result<()> {
    if let Some(k) = pl
        .segments
        .iter()
        .filter_map(|s| s.key.as_ref())
        .find(|k| k.method != "AES-128")
    {
        bail!("DRM-protected ({})", k.method);
    }
    Ok(())
}

fn resolve_hls(c: &Candidate, h: &Headers) -> Result<Vec<MediaOption>> {
    let pl = fetch_playlist(&c.url, h)?;
    if !pl.master {
        if pl.is_live() {
            bail!("live stream (not supported)");
        }
        if pl.segments.is_empty() {
            bail!("empty playlist");
        }
        check_keys(&pl)?;
        let mut o = MediaOption::new(Kind::Hls, c.url.clone());
        o.label = "HLS".into();
        o.duration = pl.total_duration;
        o.source = c.source.clone();
        o.group = c.url.clone();
        return Ok(vec![o]);
    }
    let mut vs = pl.variants.clone();
    hls::sort_variants(&mut vs);
    // Duration and encryption come from one media playlist (all variants
    // share them).
    let mut duration = 0.0;
    if let Some(best) = hls::best_variant(&vs)
        && let Ok(m) = fetch_playlist(&best.url, h)
    {
        if m.is_live() {
            bail!("live stream (not supported)");
        }
        check_keys(&m)?;
        duration = m.total_duration;
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for v in vs.iter().filter(|v| !v.is_audio_only()) {
        // One option per resolution: sort_variants puts the preferred
        // (H.264, highest bitrate) variant of each height first.
        let key = if v.height > 0 {
            v.height.to_string()
        } else {
            format!("bw{}", v.bandwidth)
        };
        if !seen.insert(key) {
            continue;
        }
        let mut o = MediaOption::new(Kind::Hls, v.url.clone());
        o.label = format!("HLS {}", v.label());
        o.audio_url = v.audio_url.clone();
        o.height = v.height;
        o.bandwidth = v.bandwidth;
        o.fps = v.frame_rate;
        o.size = hls::estimate_size(v.bandwidth, duration);
        o.duration = duration;
        o.source = c.source.clone();
        o.group = c.url.clone();
        out.push(o);
    }
    if out.is_empty() {
        bail!("master playlist without video variants");
    }
    Ok(out)
}

/// Drops options marked [`MediaOption::small`] when a real video exists,
/// then sorts best first (height, then size): what the CLI shows.
pub fn hide_small(opts: &mut Vec<MediaOption>) {
    if opts.iter().any(|o| !o.small) {
        opts.retain(|o| !o.small);
    }
    opts.sort_by(|a, b| b.height.cmp(&a.height).then(b.size.cmp(&a.size)));
}

/// [`extract`] for one page with default headers, followed by
/// [`hide_small`].
pub fn probe(page_url: &str, cancel: &CancelToken) -> Result<ExtractResult> {
    let mut res = extract(&Request::new(page_url), cancel)?;
    hide_small(&mut res.options);
    Ok(res)
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
