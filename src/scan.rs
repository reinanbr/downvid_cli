//! Generic page scan: finds MP4/HLS videos in a web page's HTML (tags,
//! metadata, JSON-LD, URLs inside scripts, iframes one level deep) and
//! resolves them into options. Port of the app's Go `scan` package (the
//! static half; the app's hidden-WebView sniffer has no CLI equivalent).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use anyhow::{Result, bail};
use regex::Regex;
use url::Url;

use crate::hls;
use crate::model::{DlOption, Kind};
use crate::net::{self, Headers};

const MEDIA_EXT: &str = "m3u8|mp4|m4v|mov";
const MAX_CANDIDATES: usize = 40;
const MAX_IFRAMES: usize = 6;
/// Smaller files are previews or fragments; hidden when a real video exists.
const MIN_VIDEO_SIZE: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub url: String,
    /// Media inside an iframe usually checks the iframe as Referer.
    pub referer: Option<String>,
}

#[derive(Debug, Default)]
pub struct PageInfo {
    pub title: String,
    pub thumbnail: String,
    pub candidates: Vec<Candidate>,
    pub iframes: Vec<String>,
}

static ABS_MEDIA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)https?://[^\s"'<>()\\{{}}|^`]+?\.(?:{MEDIA_EXT})(?:[?#][^\s"'<>()\\{{}}|^`]*)?"#
    ))
    .unwrap()
});
static REL_MEDIA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)["']((?:/|\./|\.\./)[^"'\s<>]+?\.(?:{MEDIA_EXT})(?:\?[^"'\s<>]*)?)["']"#
    ))
    .unwrap()
});
static ENC_MEDIA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)https?%3A%2F%2F[^\s"'<>&]+?(?:\.|%2E)(?:{MEDIA_EXT})[^\s"'<>&]*"#
    ))
    .unwrap()
});
static TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<(video|source|meta|iframe|embed|link)\b([^>]*)>").unwrap());
static ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*("([^"]*)"|'([^']*)'|([^\s"'>]+))"#)
        .unwrap()
});
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());
static JSONLD_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)"(?:contentUrl|embedUrl)"\s*:\s*"([^"]+)""#).unwrap());
static EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\.({MEDIA_EXT})$")).unwrap());
static ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(#[0-9]+|#[xX][0-9a-fA-F]+|[a-zA-Z]+);").unwrap());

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

/// Undoes the escapes in which URLs hide inside scripts/JSON.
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
    let mut add = |raw: &str, info: &mut PageInfo| {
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
                referer: None,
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
                        add(get(k), &mut info);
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
                    | "contenturl" => add(val, &mut info),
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
                if let Ok(u) = base.join(&unescape_html(src))
                    && (u.scheme() == "http" || u.scheme() == "https")
                    && !src.is_empty()
                {
                    info.iframes.push(u.to_string());
                }
            }
            "link" => {
                if get("rel").eq_ignore_ascii_case("preload")
                    && get("as").eq_ignore_ascii_case("video")
                {
                    add(get("href"), &mut info);
                }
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
            add(&m[1], &mut info);
        }
    }
    for m in ABS_MEDIA.find_iter(&flat) {
        add(trim_trailing(m.as_str()), &mut info);
    }
    for m in REL_MEDIA.captures_iter(&flat) {
        add(&m[1], &mut info);
    }
    for m in ENC_MEDIA.find_iter(&flat) {
        let d: String = url::form_urlencoded::parse(format!("x={}", m.as_str()).as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        if !d.is_empty() {
            add(trim_trailing(&d), &mut info);
        }
    }
    info
}

/// Ad/analytics/social iframes never hold the page's video.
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

/// Fetches a page: (document, final URL, content type). Media responses
/// are not read.
fn fetch_doc(url: &str, headers: &Headers) -> Result<(String, String, String)> {
    use ureq::ResponseExt;
    let mut h = headers.clone();
    h.insert(
        "Accept".into(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
    );
    let mut resp = net::get_ok(url, &h)?;
    let final_url = resp.get_uri().to_string();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if is_media_type(&ct) {
        return Ok((String::new(), final_url, ct));
    }
    let body = resp.body_mut().with_config().limit(8 << 20).read_to_vec()?;
    Ok((String::from_utf8_lossy(&body).into_owned(), final_url, ct))
}

/// What a scan found.
#[derive(Debug, Default)]
pub struct ScanResult {
    pub title: String,
    pub thumbnail: String,
    pub options: Vec<DlOption>,
}

/// Scans a page (or a direct media URL) and resolves every candidate.
pub fn probe(page_url: &str) -> Result<ScanResult> {
    let mut res = ScanResult::default();
    let (doc, final_url, ct) = fetch_doc(page_url, &Headers::new())?;
    let mut cands = Vec::new();
    if is_media_type(&ct) || has_media_ext(&final_url) {
        cands.push(Candidate {
            url: final_url.clone(),
            referer: None,
        });
    } else {
        let base = Url::parse(&final_url)?;
        let info = extract_page(&doc, &base);
        res.title = info.title.clone();
        res.thumbnail = info.thumbnail.clone();
        cands = info.candidates;
        // Iframes one level deep, in parallel.
        let iframes: Vec<&String> = info
            .iframes
            .iter()
            .filter(|f| !skip_iframe(f))
            .take(MAX_IFRAMES)
            .collect();
        let found: Vec<Vec<Candidate>> = std::thread::scope(|s| {
            let hs: Vec<_> = iframes
                .iter()
                .map(|f| {
                    let referer = final_url.clone();
                    s.spawn(move || {
                        let mut h = Headers::new();
                        h.insert("Referer".into(), referer);
                        let Ok((idoc, ifinal, ict)) = fetch_doc(f, &h) else {
                            return Vec::new();
                        };
                        if is_media_type(&ict) {
                            return vec![Candidate {
                                url: ifinal,
                                referer: None,
                            }];
                        }
                        let Ok(ib) = Url::parse(&ifinal) else {
                            return Vec::new();
                        };
                        extract_page(&idoc, &ib)
                            .candidates
                            .into_iter()
                            .map(|c| Candidate {
                                referer: Some(ifinal.clone()),
                                ..c
                            })
                            .collect()
                    })
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        cands.extend(found.into_iter().flatten());
    }
    let mut seen = HashSet::new();
    cands.retain(|c| seen.insert(c.url.clone()));
    cands.truncate(MAX_CANDIDATES);

    let resolved: Vec<Vec<DlOption>> = std::thread::scope(|s| {
        let hs: Vec<_> = cands
            .iter()
            .map(|c| {
                let page = final_url.clone();
                s.spawn(move || {
                    let mut h = Headers::new();
                    h.insert("Referer".into(), c.referer.clone().unwrap_or(page));
                    resolve(c, &h).unwrap_or_default()
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    // A media playlist that is also a variant of a listed master would show
    // twice; keep the master's entry (it has resolution info).
    let variants: HashSet<String> = resolved
        .iter()
        .filter(|r| r.len() > 1)
        .flatten()
        .filter(|o| o.kind == Kind::Hls)
        .map(|o| o.url.clone())
        .collect();
    let mut opts: Vec<DlOption> = Vec::new();
    for r in resolved {
        let single = r.len() == 1;
        for o in r {
            if single && o.kind == Kind::Hls && variants.contains(&o.url) {
                continue;
            }
            if !opts.iter().any(|x| x.url == o.url) {
                opts.push(o);
            }
        }
    }
    // Hide previews and fragments when the page has a real video.
    if opts
        .iter()
        .any(|o| o.size.is_none_or(|s| s >= MIN_VIDEO_SIZE))
    {
        opts.retain(|o| o.size.is_none_or(|s| s >= MIN_VIDEO_SIZE));
    }
    opts.sort_by(|a, b| b.height.cmp(&a.height).then(b.size.cmp(&a.size)));
    res.options = opts;
    Ok(res)
}

/// Turns a candidate into options: HLS playlists expand into their
/// variants, direct files are checked for type and size.
fn resolve(c: &Candidate, h: &Headers) -> Result<Vec<DlOption>> {
    let lower = c.url.to_lowercase();
    if lower.contains("m3u8") {
        return resolve_hls(&c.url, h);
    }
    let info = net::probe(&c.url, h)?;
    let ext = Url::parse(&c.url)
        .ok()
        .and_then(|u| u.path().rsplit('.').next().map(str::to_lowercase))
        .unwrap_or_default();
    let ct = info.content_type.as_str();
    if ct.contains("mpegurl") {
        return resolve_hls(&c.url, h);
    }
    let mp4_type = matches!(
        ct,
        "video/mp4" | "video/quicktime" | "video/x-m4v" | "application/mp4"
    );
    let generic = matches!(ct, "" | "application/octet-stream" | "binary/octet-stream");
    if ct.starts_with("text/html") {
        bail!("it is a web page, not a video");
    }
    let mp4_ext = matches!(ext.as_str(), "mp4" | "m4v" | "mov");
    if !(mp4_type || (generic && mp4_ext)) {
        bail!("not an MP4 video ({ct})");
    }
    if info.size.is_some_and(|s| s < 32 << 10) {
        bail!("file too small");
    }
    let name = Url::parse(&c.url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back().map(String::from))
        })
        .unwrap_or_default();
    let mut o = DlOption::new(Kind::Mp4, info.final_url);
    o.label = if ext == "mov" {
        "MOV→MP4".into()
    } else {
        "MP4".into()
    };
    if !name.is_empty() {
        o.label.push_str(" · ");
        o.label.push_str(&name.chars().take(40).collect::<String>());
    }
    o.size = info.size;
    o.size_exact = info.size.is_some();
    o.headers = h.clone();
    Ok(vec![o])
}

fn resolve_hls(url: &str, h: &Headers) -> Result<Vec<DlOption>> {
    let pl = hls::fetch_playlist(url, h)?;
    if !pl.master {
        if pl.is_live() {
            bail!("live stream");
        }
        let mut o = DlOption::new(Kind::Hls, url);
        o.label = "HLS".into();
        o.duration = pl.total_duration;
        o.headers = h.clone();
        return Ok(vec![o]);
    }
    // One option per video variant; the duration (for size estimates) comes
    // from the first variant's media playlist.
    let duration = pl
        .variants
        .first()
        .and_then(|v| hls::fetch_playlist(&v.url, h).ok())
        .map(|m| m.total_duration)
        .unwrap_or(0.0);
    let mut out: Vec<DlOption> = pl
        .variants
        .iter()
        .filter(|v| !v.is_audio_only())
        .map(|v| {
            let mut o = DlOption::new(Kind::Hls, &v.url);
            o.label = v.label();
            o.height = v.height;
            o.fps = v.frame_rate;
            o.audio_url = v.audio_url.clone();
            o.size = hls::estimate_size(v.bandwidth, duration);
            o.duration = duration;
            o.headers = h.clone();
            o
        })
        .collect();
    out.sort_by(|a, b| b.height.cmp(&a.height));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_candidates_everywhere() {
        let doc = r#"<html><head><title>Fallback &amp; title</title>
<meta property="og:title" content="My &quot;Video&quot;">
<meta property="og:image" content="/thumb.jpg">
<meta property="og:video" content="https://cdn.e.com/og.mp4">
</head><body>
<video src="/v/main.mp4" poster="p.jpg"><source src="hls/master.m3u8"></video>
<iframe src="https://player.e.com/embed/1"></iframe>
<iframe src="https://googleads.g.doubleclick.net/x"></iframe>
<script>var cfg = {"file":"https:\/\/cdn.e.com\/js.m3u8?token=1"}; var r = "/rel/clip.m4v";</script>
<a href="/player?src=https%3A%2F%2Fcdn.e.com%2Fenc.mp4&x=1">x</a>
<script type="application/ld+json">{"contentUrl":"https://cdn.e.com/ld.mp4"}</script>
</body></html>"#;
        let base = Url::parse("https://www.e.com/page/1").unwrap();
        let i = extract_page(doc, &base);
        assert_eq!(i.title, "My \"Video\"");
        assert_eq!(i.thumbnail, "https://www.e.com/thumb.jpg");
        let urls: Vec<&str> = i.candidates.iter().map(|c| c.url.as_str()).collect();
        for want in [
            "https://cdn.e.com/og.mp4",
            "https://www.e.com/v/main.mp4",
            "https://www.e.com/page/hls/master.m3u8",
            "https://cdn.e.com/js.m3u8?token=1",
            "https://www.e.com/rel/clip.m4v",
            "https://cdn.e.com/enc.mp4",
            "https://cdn.e.com/ld.mp4",
        ] {
            assert!(urls.contains(&want), "missing {want} in {urls:?}");
        }
        assert_eq!(i.iframes.len(), 2);
        assert!(skip_iframe(&i.iframes[1]));
        assert!(!skip_iframe(&i.iframes[0]));
    }

    #[test]
    fn title_fallback_and_entities() {
        let base = Url::parse("https://e.com/").unwrap();
        let i = extract_page("<title> A &#38; B &#x2F; C </title>", &base);
        assert_eq!(i.title, "A & B / C");
        assert_eq!(unescape_html("&unknown; &lt;x&gt;"), "&unknown; <x>");
    }

    #[test]
    fn ignores_blob_and_data_urls() {
        let base = Url::parse("https://e.com/").unwrap();
        let i = extract_page(
            r#"<video src="blob:https://e.com/1"></video><source src="data:video/mp4;base64,AA">"#,
            &base,
        );
        assert!(i.candidates.is_empty());
    }

    #[test]
    fn media_extension() {
        assert!(has_media_ext("https://e.com/a/b.MP4?x=1"));
        assert!(!has_media_ext("https://e.com/a.mp4x"));
    }
}
