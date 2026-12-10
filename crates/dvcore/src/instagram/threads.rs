//! Threads posts use Instagram's media schema. The post page, as served to a
//! browser, embeds the post (and related ones) in its ServerJS data
//! (`<script type="application/json" data-sjs>`); a client sends those
//! scripts, or the raw page, and [`parse_threads`] picks the shared post by
//! code. [`fetch_page`] does the page request itself (server side).

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::{InstaError, Item, Query, build, fetch_page as get_page, re};
use crate::error::ResultExt;
use crate::model::ExtractResult;

/// The query of a Threads link: the same JSON as the Go core's `Query`, with
/// `kind` `"threads"`, the post `shortcode` and the `referer` page to open.
pub type ThreadsQuery = Query;

static RE_POST: LazyLock<Regex> =
    LazyLock::new(|| re(r"threads\.(?:net|com)/(?:@([A-Za-z0-9_.]+)/post|t)/([A-Za-z0-9_-]{6,})"));
static RE_SHARE: LazyLock<Regex> =
    LazyLock::new(|| re(r"threads\.(?:net|com)/share/[A-Za-z0-9_-]+"));
static RE_JSON_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?s)<script type="application/json"[^>]*>(.*?)</script>"#));

/// Builds the query of a Threads link: kind `"threads"`, the post code and
/// the page to open. Share links (`threads.com/share/<id>`, from the app's
/// share button) redirect to the post: no code yet, the client reports the
/// final URL.
pub fn new_threads_query(url: &str) -> Result<ThreadsQuery, InstaError> {
    let Some(m) = RE_POST.captures(url) else {
        if RE_SHARE.is_match(url) {
            return Ok(Query {
                kind: "threads".into(),
                referer: url.to_string(),
                ..Default::default()
            });
        }
        return Err(InstaError::NotThreadsPost);
    };
    let code = m[2].to_string();
    let referer = match m.get(1) {
        Some(user) => format!("https://www.threads.com/@{}/post/{code}", user.as_str()),
        None => format!("https://www.threads.com/t/{code}"),
    };
    Ok(Query {
        kind: "threads".into(),
        media_id: super::media_id(&code),
        shortcode: code,
        referer,
        ..Default::default()
    })
}

/// What a client sends: the page's URL plus its scripts or HTML.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Page {
    #[serde(deserialize_with = "super::nul")]
    url: String,
    #[serde(deserialize_with = "super::nul")]
    scripts: Vec<String>,
    #[serde(deserialize_with = "super::nul")]
    html: String,
}

/// Reads the post page data: what the client sends (`{"url","scripts"}` or
/// `{"url","html"}`), a JSON array with the contents of the page's data-sjs
/// scripts, or the page's HTML. An empty `code` is taken from the page URL
/// (share links). The result's `extractor` is `"threads"`.
pub fn parse_threads(body: &[u8], code: &str) -> Result<ExtractResult, InstaError> {
    let text = String::from_utf8_lossy(body);
    let mut s = text.trim().to_string();
    let mut code = code.to_string();
    let mut blobs: Vec<String> = Vec::new();
    if s.starts_with('{') {
        let page: Page = serde_json::from_str(&s)
            .map_err(|e| InstaError::Failed(format!("invalid Threads page data: {e}")))?;
        if code.is_empty()
            && let Some(m) = RE_POST.captures(&page.url)
        {
            code = m[2].to_string();
        }
        blobs = page.scripts;
        s = page.html;
    }
    if code.is_empty() {
        return Err(InstaError::NotThreadsPost);
    }
    if s.starts_with('[') {
        blobs = serde_json::from_str(&s)
            .map_err(|e| InstaError::Failed(format!("invalid Threads page data: {e}")))?;
    } else if !s.is_empty() {
        blobs.extend(RE_JSON_SCRIPT.captures_iter(&s).map(|m| m[1].to_string()));
    }

    let needle = format!("\"{code}\"");
    let mut post: Option<Item> = None;
    for b in &blobs {
        if !b.contains(&needle) {
            continue;
        }
        for v in decode_all(b) {
            if let Some(p) = find_post(&v, &code)
                && post.as_ref().is_none_or(|cur| !cur.has_media())
            {
                post = Some(p);
            }
        }
    }
    // Login wall or removed post.
    let mut post = post.ok_or(InstaError::Unavailable)?;
    if !post.has_media() && post.has_text_info() {
        let shared = post
            .shared_posts()
            .into_iter()
            .find(|p| p.has_media())
            .cloned();
        if let Some(p) = shared {
            post = p;
        }
    }
    if !post.has_media() {
        return Err(InstaError::NoMedia);
    }
    let page_url = if post.user.username.is_empty() || post.code.is_empty() {
        format!("https://www.threads.com/t/{code}")
    } else {
        format!(
            "https://www.threads.com/@{}/post/{}",
            post.user.username, post.code
        )
    };
    build(&post, &page_url, "threads")
}

/// Decodes a JSON document, or a GraphQL response streamed as one JSON
/// object per line (optionally behind Meta's `for (;;);` guard).
fn decode_all(b: &str) -> Vec<Value> {
    let b = b.trim();
    let b = b.strip_prefix("for (;;);").unwrap_or(b);
    if let Ok(v) = serde_json::from_str::<Value>(b) {
        return vec![v];
    }
    b.split('\n')
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .collect()
}

/// Walks decoded JSON for the media object with this code, preferring one
/// that has media.
fn find_post(v: &Value, code: &str) -> Option<Item> {
    fn walk(v: &Value, code: &str, found: &mut Option<Item>) {
        match v {
            Value::Object(o) => {
                if o.get("code").and_then(Value::as_str) == Some(code)
                    && o.contains_key("image_versions2")
                    && let Ok(it) = serde_json::from_value::<Item>(v.clone())
                    && found
                        .as_ref()
                        .is_none_or(|f| !f.has_media() && it.has_media())
                {
                    *found = Some(it);
                }
                for c in o.values() {
                    walk(c, code, found);
                }
            }
            Value::Array(a) => {
                for c in a {
                    walk(c, code, found);
                }
            }
            _ => {}
        }
    }
    let mut found = None;
    walk(v, code, &mut found);
    found
}

/// Fetches a Threads post page (share links redirect to the post) and
/// parses the post it embeds (server side; blocking).
pub fn fetch_page(q: &ThreadsQuery) -> crate::Result<ExtractResult> {
    let (page, final_url, _) = get_page(&q.referer).context("Threads page")?;
    let code = if q.shortcode.is_empty() {
        // Share link: the code comes from the post URL it redirected to.
        match new_threads_query(&final_url) {
            Ok(fq) if !fq.shortcode.is_empty() => fq.shortcode,
            _ => {
                return Err(crate::Error::msg(
                    "the Threads share link did not lead to a post",
                ));
            }
        }
    } else {
        q.shortcode.clone()
    };
    Ok(parse_threads(&page, &code)?)
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;
    use crate::model::Kind;

    #[test]
    fn threads_query() {
        for (u, want) in [
            (
                "https://www.threads.com/@example_user/post/DTvidE0xAmp?xmt=abc",
                "https://www.threads.com/@example_user/post/DTvidE0xAmp",
            ),
            (
                "https://www.threads.net/@a.b_c/post/DTvidE0xAmp/media",
                "https://www.threads.com/@a.b_c/post/DTvidE0xAmp",
            ),
            (
                "https://threads.net/t/DTvidE0xAmp",
                "https://www.threads.com/t/DTvidE0xAmp",
            ),
        ] {
            let q = new_threads_query(u).unwrap();
            assert_eq!(q.shortcode, "DTvidE0xAmp", "{u}");
            assert_eq!(q.referer, want);
            assert_eq!(q.kind, "threads");
        }
        let q = new_threads_query("https://www.threads.com/share/_6Jr3daHS/").unwrap();
        assert_eq!(q.shortcode, "");
        assert_eq!(q.referer, "https://www.threads.com/share/_6Jr3daHS/");
        assert_eq!(
            new_threads_query("https://www.threads.com/@example_user"),
            Err(InstaError::NotThreadsPost)
        );
    }

    #[test]
    fn parse_video() {
        let b = fixture("threads_post.html");
        let r = parse_threads(&b, "DTvidE0xAmp").unwrap();
        assert_eq!(r.title, "@example_user - Sunset at the beach");
        assert!(!r.thumbnail.is_empty());
        assert_eq!(r.extractor, "threads");
        assert_eq!(
            r.page_url,
            "https://www.threads.com/@example_user/post/DTvidE0xAmp"
        );
        assert!(r.options.len() >= 2);
        assert_eq!(r.options[0].kind, Kind::Merge);
        assert_eq!(r.options[0].height, 1080);
        assert!(r.options[0].audio_url.is_some());
        assert_eq!(r.options.last().unwrap().kind, Kind::Mp4);
        for o in &r.options {
            assert_eq!(o.source, "threads");
            assert_eq!(o.group, r.page_url);
        }
        assert_eq!(r.audio_options.len(), 2);
        assert_eq!(r.audio_options[0].source, "threads");
        assert!(r.music.unwrap().duration > 0.0);
    }

    #[test]
    fn parse_quote_and_scripts() {
        let b = fixture("threads_post.html");
        let html = String::from_utf8(b.clone()).unwrap();
        // What a client sends: the data-sjs scripts as a JSON array.
        let re = Regex::new(r"(?s)<script[^>]*>(.*?)</script>").unwrap();
        let scripts: Vec<String> = re.captures_iter(&html).map(|m| m[1].to_string()).collect();
        let arr = serde_json::to_vec(&scripts).unwrap();

        // Text post quoting the video: the quoted media is offered.
        let r = parse_threads(&arr, "DTtextOnly1").unwrap();
        assert_eq!(r.options[0].kind, Kind::Merge);
        assert_eq!(
            parse_threads(&arr, "DTrelated01").unwrap_err(),
            InstaError::NoMedia
        );
        // Share link: the code comes from the URL the client landed on.
        let page = serde_json::to_vec(&serde_json::json!({
            "url": "https://www.threads.com/@example_user/post/DTvidE0xAmp?xmt=x&slof=1",
            "scripts": scripts,
        }))
        .unwrap();
        let r = parse_threads(&page, "").unwrap();
        assert_eq!(
            r.page_url,
            "https://www.threads.com/@example_user/post/DTvidE0xAmp"
        );
        let page = serde_json::to_vec(&serde_json::json!({
            "url": "https://www.threads.com/@example_user/post/DTvidE0xAmp",
            "html": html,
        }))
        .unwrap();
        parse_threads(&page, "").unwrap();
        // GraphQL response fetched by the page, streamed as JSON lines.
        let post = decode_all(&scripts[1]).pop().unwrap();
        let line = serde_json::to_string(&post).unwrap();
        let streamed =
            format!("for (;;);{{\"data\":{{\"x\":1}}}}\n{line}\n{{\"extensions\":{{}}}}");
        let page = serde_json::to_vec(&serde_json::json!({
            "url": "https://www.threads.com/@example_user/post/DTvidE0xAmp",
            "scripts": [streamed],
        }))
        .unwrap();
        parse_threads(&page, "").unwrap();
        assert_eq!(
            parse_threads(b"<html>login</html>", "DTvidE0xAmp").unwrap_err(),
            InstaError::Unavailable
        );
        assert_eq!(
            parse_threads(b"<html>login</html>", "").unwrap_err(),
            InstaError::NotThreadsPost
        );
    }
}
