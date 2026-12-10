//! Instagram: turns the logged-out post data (the
//! `PolarisLoggedOutDesktopWWWPostRootContentQuery` GraphQL answer, the same
//! request instagram.com makes for visitors), the logged-in media info API
//! (`{"items":[...]}`) and the stories API (`{"reels":{...}}`) into download
//! options. The Threads side lives in [`threads`].
//!
//! Two ways to get the raw answer:
//!
//! * a client (the Android WebView, the browser extension) runs the request
//!   with its own session; [`new_query`] builds what it needs (the JSON is
//!   the Go core's `Query`) and [`parse`] reads the answer;
//! * the server side: [`fetch_public`] runs the logged-out query itself.
//!
//! # Results
//!
//! The Go core's `instagram.Result` (`scan.Result` plus `uploader`,
//! `audioOptions` and `music`) is [`ExtractResult`]: its JSON is the same,
//! `extractor` is `"instagram"` (or `"threads"`) and `music` is `Some` only
//! when the post has a DASH audio track.
//!
//! # Errors
//!
//! The pure functions return [`InstaError`], a small typed enum whose
//! [`InstaError::code`] is the Go core's `Code(err)` string (`"unavailable"`,
//! `"login"`, `"notfound"`, `"nomedia"`, or `""`), which the Android JNI
//! layer sends back as `"code"`. `InstaError` converts into
//! [`Error::Extract`] (so `?` works in functions returning
//! [`crate::Result`]); [`code`] recovers the Go code from such an [`Error`].
//! The fetch functions return [`crate::Result`].

pub mod threads;

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{Error, ErrorCode, ResultExt};
use crate::model::{AudioFormat, AudioQuality, ExtractResult, Kind, MediaOption};
use crate::music::Basic;
use crate::net::{self, Headers};
use ureq::ResponseExt;

/// The `X-IG-App-ID` of Instagram's web app.
pub const APP_ID: &str = "936619743392459";
/// Fallback GraphQL document id: the page preloads the current one
/// (Instagram rotates it; `27130156389949648` was the previous one).
pub const DOC_ID: &str = "28256812867323632";
/// The GraphQL query's friendly name.
pub const FRIENDLY_NAME: &str = "PolarisLoggedOutDesktopWWWPostRootContentQuery";

const MSG_NOT_POST: &str = "not an Instagram post/reel link";
const MSG_UNAVAILABLE: &str = "this content is only visible to people signed in to Instagram";
const MSG_LOGIN: &str = "the Instagram session expired: sign in again";
const MSG_NOT_FOUND: &str =
    "content not found: a private profile you don't follow, a removed post or an expired story";
const MSG_STORY_LIST: &str =
    "Instagram did not list these stories: open one story and download it from there";
const MSG_NOT_THREADS: &str = "not a Threads post link";
const MSG_NO_MEDIA: &str = "this Threads post has no photo or video";

/// Why an Instagram or Threads link or answer was not usable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstaError {
    /// A profile or other link that is not a post, reel or story.
    #[error("{MSG_NOT_POST}")]
    NotPost,
    /// A Threads link that is not a post.
    #[error("{MSG_NOT_THREADS}")]
    NotThreadsPost,
    /// Instagram did not serve the post to a logged-out visitor: private
    /// account, restricted (age or sensitive content) or removed.
    #[error("{MSG_UNAVAILABLE}")]
    Unavailable,
    /// The logged-in session is missing or expired.
    #[error("{MSG_LOGIN}")]
    LoginRequired,
    /// Not visible even logged in (private account not followed, removed
    /// post, expired story). The text is a detail (may be empty).
    #[error("{}", not_found_text(.0))]
    NotFound(String),
    /// Instagram no longer lists a user's (or a highlight's) stories; one
    /// story (its link) still works.
    #[error("{MSG_STORY_LIST}")]
    StoryList,
    /// A text-only Threads post.
    #[error("{MSG_NO_MEDIA}")]
    NoMedia,
    /// Anything else (bad data, no media in the post).
    #[error("{0}")]
    Failed(String),
}

fn not_found_text(detail: &str) -> String {
    if detail.is_empty() {
        MSG_NOT_FOUND.to_string()
    } else {
        format!("{MSG_NOT_FOUND} ({detail})")
    }
}

impl InstaError {
    /// The Go core's `Code(err)`: `"unavailable"` (offer the login),
    /// `"login"`, `"notfound"`, `"nomedia"`, or `""` for the rest.
    pub fn code(&self) -> &'static str {
        match self {
            InstaError::Unavailable => "unavailable",
            InstaError::LoginRequired => "login",
            InstaError::NotFound(_) => "notfound",
            InstaError::NoMedia => "nomedia",
            _ => "",
        }
    }

    /// The API [`ErrorCode`] this maps to in [`Error::Extract`].
    pub fn error_code(&self) -> ErrorCode {
        match self {
            InstaError::Unavailable | InstaError::LoginRequired => ErrorCode::LoginRequired,
            InstaError::NotFound(_) => ErrorCode::NotFound,
            InstaError::NoMedia => ErrorCode::NoMedia,
            InstaError::NotPost | InstaError::NotThreadsPost => ErrorCode::Unsupported,
            InstaError::StoryList | InstaError::Failed(_) => ErrorCode::Failed,
        }
    }
}

impl From<InstaError> for Error {
    fn from(e: InstaError) -> Self {
        Error::Extract {
            code: e.error_code(),
            message: e.to_string(),
            unsupported: matches!(e, InstaError::NotPost | InstaError::NotThreadsPost),
        }
    }
}

/// The Go core's `Code(err)` for an [`Error`] that came from this module
/// (an [`InstaError`] converted into [`Error::Extract`]): `"unavailable"`,
/// `"login"`, `"notfound"`, `"nomedia"`, or `""`.
pub fn code(err: &Error) -> &'static str {
    let Error::Extract { message, .. } = err.root() else {
        return "";
    };
    match message.as_str() {
        MSG_UNAVAILABLE => "unavailable",
        MSG_LOGIN => "login",
        MSG_NO_MEDIA => "nomedia",
        m if m == MSG_NOT_FOUND || m.starts_with(&format!("{MSG_NOT_FOUND} (")) => "notfound",
        _ => "",
    }
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("valid regex")
}

static RE_SHORTCODE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"instagram\.com/(?:[A-Za-z0-9_.]+/)?(?:p|reel|reels|tv)/([A-Za-z0-9_-]{6,})")
});
// A story (/stories/user/pk/) or all of a user's current stories
// (/stories/user/).
static RE_STORY: LazyLock<Regex> =
    LazyLock::new(|| re(r"instagram\.com/stories/([A-Za-z0-9_.]+)(?:/([0-9]+))?/?(?:[?#]|$)"));
// A highlight (saved stories): /stories/highlights/<id>/.
static RE_HIGHLIGHT: LazyLock<Regex> =
    LazyLock::new(|| re(r"instagram\.com/stories/highlights/([0-9]+)"));

/// Extracts the post code from a post, reel or tv URL.
pub fn shortcode(url: &str) -> Result<String, InstaError> {
    RE_SHORTCODE
        .captures(url)
        .map(|m| m[1].to_string())
        .ok_or(InstaError::NotPost)
}

/// Converts a shortcode to the numeric media id (base64 alphabet; the
/// shortcodes of private posts carry extra characters after the first 11).
/// Overflow wraps and unknown characters count as -1, like the Go core.
pub fn media_id(code: &str) -> String {
    const ABC: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut n: u64 = 0;
    for (i, c) in code.char_indices() {
        if i == 11 {
            break;
        }
        let v = ABC.find(c).map_or(u64::MAX, |p| p as u64);
        n = n.wrapping_mul(64).wrapping_add(v);
    }
    n.to_string()
}

#[allow(clippy::ptr_arg)] // serde's skip_serializing_if passes &String
fn is_empty_str(s: &String) -> bool {
    s.is_empty()
}

/// What a client needs to make the request (the Go core's `Query`, same
/// JSON). `kind` is `"post"` (post, reel, carousel), `"story"` (needs the
/// logged-in session: one story with `story_pk`, all of `username`'s
/// current stories without it, or a highlight with `reel_id`
/// `"highlight:<id>"`) or `"threads"` (see [`threads`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Query {
    /// `"post"`, `"story"` or `"threads"`.
    pub kind: String,
    /// The numeric media id (a story's pk for stories).
    #[serde(rename = "mediaId", skip_serializing_if = "is_empty_str")]
    pub media_id: String,
    /// The account of a story.
    #[serde(skip_serializing_if = "is_empty_str")]
    pub username: String,
    /// The linked story's pk.
    #[serde(rename = "storyPk", skip_serializing_if = "is_empty_str")]
    pub story_pk: String,
    /// `"highlight:<id>"` for a highlight.
    #[serde(rename = "reelId", skip_serializing_if = "is_empty_str")]
    pub reel_id: String,
    /// The post code (empty for stories and Threads share links).
    pub shortcode: String,
    /// `X-IG-App-ID`.
    #[serde(rename = "appId")]
    pub app_id: String,
    /// GraphQL document id (fallback; the page has the current one).
    #[serde(rename = "docId")]
    pub doc_id: String,
    /// GraphQL friendly name.
    #[serde(rename = "friendlyName")]
    pub friendly_name: String,
    /// The GraphQL `variables` JSON.
    pub variables: String,
    /// The page to open (and send as Referer).
    pub referer: String,
}

/// Builds the [`Query`] for a post, reel, story or highlight link.
pub fn new_query(url: &str) -> Result<Query, InstaError> {
    if let Some(m) = RE_HIGHLIGHT.captures(url) {
        return Ok(Query {
            kind: "story".into(),
            reel_id: format!("highlight:{}", &m[1]),
            app_id: APP_ID.into(),
            referer: format!("https://www.instagram.com/stories/highlights/{}/", &m[1]),
            ..Default::default()
        });
    }
    if let Some(m) = RE_STORY.captures(url) {
        let mut referer = format!("https://www.instagram.com/stories/{}/", &m[1]);
        let pk = m.get(2).map_or("", |g| g.as_str());
        if !pk.is_empty() {
            referer.push_str(pk);
            referer.push('/');
        }
        // A story is a media item: its pk is the media id (media info API).
        return Ok(Query {
            kind: "story".into(),
            username: m[1].to_string(),
            story_pk: pk.to_string(),
            media_id: pk.to_string(),
            app_id: APP_ID.into(),
            referer,
            ..Default::default()
        });
    }
    let code = shortcode(url)?;
    let id = media_id(&code);
    let variables = serde_json::json!({ "media_id": id }).to_string();
    Ok(Query {
        kind: "post".into(),
        media_id: id,
        shortcode: code.clone(),
        app_id: APP_ID.into(),
        doc_id: DOC_ID.into(),
        friendly_name: FRIENDLY_NAME.into(),
        variables,
        referer: format!("https://www.instagram.com/p/{code}/"),
        ..Default::default()
    })
}

// ---- response

/// JSON `null` becomes the default value (Go's decoder leaves the field).
pub(crate) fn nul<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Instagram's `pk`: a JSON number or a string, kept as text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PkString(String);

impl<'de> Deserialize<'de> for PkString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            S(String),
            N(serde_json::Number),
            Null(()),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::S(s) => PkString(s),
            Raw::N(n) => PkString(n.to_string()),
            Raw::Null(()) => PkString::default(),
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Candidate {
    #[serde(deserialize_with = "nul")]
    url: String,
    #[serde(deserialize_with = "nul")]
    width: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Owner {
    #[serde(deserialize_with = "nul")]
    username: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Caption {
    #[serde(deserialize_with = "nul")]
    text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ImageVersions {
    #[serde(deserialize_with = "nul")]
    candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ShareInfo {
    reposted_post: Option<Box<Item>>,
    quoted_post: Option<Box<Item>>,
    quoted_attachment_post: Option<Box<Item>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct TextPostAppInfo {
    #[serde(deserialize_with = "nul")]
    share_info: ShareInfo,
}

/// A media item (Instagram and Threads share the schema).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Item {
    /// 1 photo, 2 video, 8 carousel.
    #[serde(deserialize_with = "nul")]
    media_type: i64,
    #[serde(deserialize_with = "nul")]
    pub(crate) code: String,
    #[serde(deserialize_with = "nul")]
    pk: PkString,
    #[serde(deserialize_with = "nul")]
    id: String,
    #[serde(deserialize_with = "nul")]
    original_width: i64,
    #[serde(deserialize_with = "nul")]
    original_height: i64,
    #[serde(deserialize_with = "nul")]
    pub(crate) video_versions: Vec<Candidate>,
    #[serde(deserialize_with = "nul")]
    pub(crate) video_dash_manifest: String,
    #[serde(deserialize_with = "nul")]
    image_versions2: ImageVersions,
    #[serde(deserialize_with = "nul")]
    pub(crate) carousel_media: Vec<Item>,
    #[serde(deserialize_with = "nul")]
    pub(crate) user: Owner,
    caption: Option<Caption>,
    /// Threads: reposts and quotes carry the media in the shared post.
    text_post_app_info: Option<TextPostAppInfo>,
}

impl Item {
    pub(crate) fn has_media(&self) -> bool {
        !self.image_versions2.candidates.is_empty()
            || !self.video_versions.is_empty()
            || !self.video_dash_manifest.is_empty()
            || !self.carousel_media.is_empty()
    }

    /// The posts a repost or quote carries, in the Go core's order.
    pub(crate) fn shared_posts(&self) -> Vec<&Item> {
        let Some(t) = &self.text_post_app_info else {
            return Vec::new();
        };
        let si = &t.share_info;
        [
            &si.reposted_post,
            &si.quoted_post,
            &si.quoted_attachment_post,
        ]
        .into_iter()
        .filter_map(|p| p.as_deref())
        .collect()
    }

    pub(crate) fn has_text_info(&self) -> bool {
        self.text_post_app_info.is_some()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Reel {
    #[serde(deserialize_with = "nul")]
    id: PkString,
    /// Highlights.
    #[serde(deserialize_with = "nul")]
    title: String,
    /// Story pages name the user here only.
    #[serde(deserialize_with = "nul")]
    user: Owner,
    #[serde(deserialize_with = "nul")]
    items: Vec<Item>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Media {
    if_not_gated_logged_out: Option<Item>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Data {
    xig_polaris_media: Option<Media>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GqlError {
    #[serde(deserialize_with = "nul")]
    message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Response {
    #[serde(deserialize_with = "nul")]
    data: Data,
    #[serde(deserialize_with = "nul")]
    errors: Vec<GqlError>,
    // Logged-in REST APIs.
    #[serde(deserialize_with = "nul")]
    items: Vec<Item>,
    reels: Option<BTreeMap<String, Reel>>,
    reels_media: Option<Vec<Reel>>,
    #[serde(deserialize_with = "nul")]
    message: String,
    #[serde(deserialize_with = "nul")]
    status: String,
}

/// Reads a raw answer: the logged-out GraphQL query, the logged-in media
/// info API (`{"items":[...]}`) or the stories API (`{"reels":{...}}` or
/// `{"reels_media":[...]}`), in which case `story_pk` selects the story.
pub fn parse(body: &[u8], story_pk: &str) -> Result<ExtractResult, InstaError> {
    let text = String::from_utf8_lossy(body);
    let s = text.trim();
    let s = s.strip_prefix("for (;;);").unwrap_or(s);
    if !s.starts_with('{') {
        return Err(InstaError::Failed(
            "Instagram returned no data (temporary block?)".into(),
        ));
    }
    let mut resp: Response = serde_json::from_str(s)
        .map_err(|e| InstaError::Failed(format!("invalid Instagram response: {e}")))?;

    if resp.status == "fail" {
        let m = resp.message.to_lowercase();
        return Err(if m.contains("login") || m.contains("checkpoint") {
            InstaError::LoginRequired
        } else if m == "story_list_unavailable" {
            InstaError::StoryList
        } else {
            InstaError::NotFound(resp.message)
        });
    }
    if resp.reels.is_some() || resp.reels_media.is_some() {
        let mut reels = resp.reels_media.take().unwrap_or_default();
        if let Some(map) = resp.reels.take().filter(|m| !m.is_empty()) {
            reels = map
                .into_iter()
                .map(|(key, mut r)| {
                    if r.id.0.is_empty() {
                        r.id = PkString(key);
                    }
                    r
                })
                .collect();
            reels.sort_by(|a, b| a.id.0.cmp(&b.id.0));
        }
        return parse_stories(reels, story_pk);
    }
    if !resp.items.is_empty() && !story_pk.is_empty() {
        // Media info of a story.
        let reel = Reel {
            items: resp.items,
            ..Default::default()
        };
        return parse_stories(vec![reel], story_pk);
    }
    if !resp.items.is_empty() {
        let p = resp.items.swap_remove(0);
        return build(
            &p,
            &format!("https://www.instagram.com/p/{}/", p.code),
            "instagram",
        );
    }
    let has_media = resp.data.xig_polaris_media.is_some();
    if !resp.errors.is_empty() && !has_media {
        return Err(InstaError::Failed(format!(
            "Instagram: {}",
            resp.errors[0].message
        )));
    }
    match resp
        .data
        .xig_polaris_media
        .and_then(|m| m.if_not_gated_logged_out)
    {
        Some(p) => build(
            &p,
            &format!("https://www.instagram.com/p/{}/", p.code),
            "instagram",
        ),
        None => Err(InstaError::Unavailable),
    }
}

/// The story `story_pk`, or with no `story_pk` every story of the (first)
/// reel, one item each like a carousel.
fn parse_stories(mut reels: Vec<Reel>, story_pk: &str) -> Result<ExtractResult, InstaError> {
    // The reel holding the linked story, else the first one with items.
    let mut found: Option<usize> = None;
    let mut focus = 0usize;
    for (i, reel) in reels.iter().enumerate() {
        for (j, it) in reel.items.iter().enumerate() {
            if !story_pk.is_empty()
                && (it.pk.0 == story_pk
                    || it.id == story_pk
                    || it.id.starts_with(&format!("{story_pk}_")))
            {
                found = Some(i);
                focus = j + 1;
            }
        }
        if found.is_none() && !reel.items.is_empty() {
            found = Some(i);
        }
    }
    let Some(idx) = found else {
        return Err(InstaError::NotFound("no current stories".into()));
    };
    let r = reels.swap_remove(idx);
    let (reel_id, reel_title, reel_user) = (r.id.0, r.title, r.user);
    let mut items = r.items;
    for it in &mut items {
        if it.user.username.is_empty() {
            it.user = reel_user.clone();
        }
    }
    let first = items[0].clone();
    let mut page_url = format!("https://www.instagram.com/stories/{}/", first.user.username);
    if let Some(id) = reel_id.strip_prefix("highlight:") {
        page_url = format!("https://www.instagram.com/stories/highlights/{id}/");
    } else if focus > 0 {
        page_url.push_str(story_pk);
        page_url.push('/');
    }
    let many = items.len() > 1;
    let p = if many {
        // Every story, one item each: the user picks which to save.
        Item {
            media_type: 8,
            carousel_media: items,
            user: first.user.clone(),
            image_versions2: first.image_versions2.clone(),
            ..Default::default()
        }
    } else if !story_pk.is_empty() && focus == 0 {
        return Err(InstaError::NotFound(String::new()));
    } else {
        first.clone()
    };
    let mut res = build(&p, &page_url, "instagram")?;
    res.title = story_title(&res.title, &first.user.username, &reel_title);
    if many {
        res.pick_items = true;
        res.focus_item = focus as u32;
    }
    Ok(res)
}

/// `"@user - Story"` (or the highlight's name) for stories without a
/// caption.
fn story_title(t: &str, user: &str, highlight: &str) -> String {
    if user.is_empty() || t != format!("@{user}") {
        return t.to_string();
    }
    if highlight.is_empty() {
        format!("{t} - Story")
    } else {
        format!("{t} - {highlight}")
    }
}

/// Turns a media item (Instagram or Threads, same schema) into options
/// tagged with `source`.
pub(crate) fn build(p: &Item, page_url: &str, source: &str) -> Result<ExtractResult, InstaError> {
    let mut res = ExtractResult {
        uploader: p.user.username.clone(),
        page_url: page_url.to_string(),
        title: title(p, source),
        thumbnail: best_image(&p.image_versions2.candidates),
        extractor: source.to_string(),
        ..Default::default()
    };
    if p.media_type == 8 || !p.carousel_media.is_empty() {
        // One option per item, in the best quality; the sheet lets the user
        // tick which items to download.
        let n = p.carousel_media.len();
        for (i, it) in p.carousel_media.iter().enumerate() {
            let mut opts = item_options(it, &format!("{}/{} · ", i + 1, n), false);
            if opts.is_empty() {
                continue;
            }
            let mut o = opts.swap_remove(0);
            o.item = (i + 1) as u32;
            o.item_count = n as u32;
            let thumb = best_image(&it.image_versions2.candidates);
            o.item_thumb = (!thumb.is_empty()).then_some(thumb);
            res.options.push(o);
        }
    } else {
        res.options = item_options(p, "", true);
        let d = parse_dash(&p.video_dash_manifest);
        if !d.audio.is_empty() {
            res.audio_options = audio_options(&d, source);
            res.music = Some(Basic {
                title: res.title.clone(),
                uploader: p.user.username.clone(),
                duration: d.duration,
                thumbnail: res.thumbnail.clone(),
                ..Default::default()
            });
        }
    }
    if res.options.is_empty() {
        return Err(InstaError::Failed("no media found in the post".into()));
    }
    for (i, o) in res.options.iter_mut().enumerate() {
        o.id = format!("i{i}");
        o.source = source.to_string();
        o.group = res.page_url.clone();
    }
    Ok(res)
}

fn px(n: i64) -> u32 {
    n.clamp(0, i64::from(u32::MAX)) as u32
}

/// A photo gives one image option; a video gives the DASH renditions (best
/// quality; video + audio merged) and the progressive MP4 (H.264, plays
/// everywhere).
fn item_options(it: &Item, prefix: &str, all: bool) -> Vec<MediaOption> {
    if it.media_type == 1 || (it.video_versions.is_empty() && it.video_dash_manifest.is_empty()) {
        let u = best_image(&it.image_versions2.candidates);
        if u.is_empty() {
            return Vec::new();
        }
        let mut label = format!("{prefix}Photo");
        if it.original_width > 0 {
            label.push_str(&format!(" · {}×{}", it.original_width, it.original_height));
        }
        let mut o = MediaOption::new(Kind::Image, u);
        o.label = label;
        o.height = px(it.original_height);
        return vec![o];
    }

    let mut opts = Vec::new();
    let dash = parse_dash(&it.video_dash_manifest);
    if !dash.audio.is_empty() {
        let mut reps = dash.video.iter().collect::<Vec<_>>();
        if !all && reps.len() > 1 {
            reps.truncate(1); // carousel items: only the best of each video
        }
        for r in reps {
            let codec = codec_name(&r.codecs);
            let mut o = MediaOption::new(Kind::Merge, r.url.clone());
            o.label = format!("{prefix}{}p · {codec}", r.short());
            o.audio_url = Some(dash.audio.clone());
            o.height = px(r.short());
            o.bandwidth = r.bandwidth.max(0) as u64;
            o.size = size_of(r.bandwidth + dash.audio_bandwidth, dash.duration);
            o.duration = dash.duration;
            o.vcodec = codec;
            opts.push(o);
        }
    }
    if let Some(v) = it.video_versions.first() {
        // Progressive MP4 (H.264 + AAC, usually 720p): no merge needed and
        // plays on any device. Height 0 keeps it after the DASH renditions.
        let mut o = MediaOption::new(Kind::Mp4, v.url.clone());
        o.label = format!("{prefix}MP4 · H.264 (compatible)");
        o.duration = dash.duration;
        opts.push(o);
    }
    opts
}

/// The DASH audio track copied as M4A, or encoded to MP3.
fn audio_options(d: &Dash, source: &str) -> Vec<MediaOption> {
    let kbps = d.audio_bandwidth as f64 / 1000.0;
    let mk = |format: AudioFormat, quality: AudioQuality, label: String, k: f64| {
        let mut o = MediaOption::new(Kind::Audio, d.audio.clone());
        o.audio_format = Some(format);
        o.audio_quality = Some(quality);
        o.label = label;
        o.size = size_of((k * 1000.0) as i64, d.duration);
        o.duration = d.duration;
        o.source = source.to_string();
        o
    };
    vec![
        mk(
            AudioFormat::M4a,
            AudioQuality::Copy,
            format!("M4A · AAC {kbps:.0} kbps · original"),
            kbps,
        ),
        // The source is ~64 kbps: 320 kbps would only waste space.
        mk(
            AudioFormat::Mp3,
            AudioQuality::Mp3V0,
            "MP3 · V0".to_string(),
            f64::min(245.0, kbps * 2.0),
        ),
    ]
}

fn best_image(cs: &[Candidate]) -> String {
    let (mut best, mut bw) = ("", -1i64);
    for (i, c) in cs.iter().enumerate() {
        // Candidates are listed largest first; widths may be missing.
        let w = if c.width == 0 {
            1_000_000 - i as i64
        } else {
            c.width
        };
        if w > bw {
            best = &c.url;
            bw = w;
        }
    }
    best.to_string()
}

/// `"@user - first caption line"`; `source` names the site when both are
/// missing.
fn title(p: &Item, source: &str) -> String {
    let mut t = p
        .caption
        .as_ref()
        .map(|c| c.text.split('\n').next().unwrap_or("").trim().to_string())
        .unwrap_or_default();
    if t.chars().count() > 80 {
        t = t.chars().take(79).collect::<String>() + "…";
    }
    let user = &p.user.username;
    match (t.is_empty(), user.is_empty()) {
        (true, true) if source == "threads" => "Threads".into(),
        (true, true) => "Instagram".into(),
        (true, false) => format!("@{user}"),
        (false, true) => t,
        (false, false) => format!("@{user} - {t}"),
    }
}

fn size_of(bandwidth: i64, dur: f64) -> Option<u64> {
    if bandwidth <= 0 || dur <= 0.0 {
        return None;
    }
    Some((bandwidth as f64 / 8.0 * dur) as u64)
}

fn codec_name(c: &str) -> String {
    if c.starts_with("vp09") {
        "VP9".into()
    } else if c.starts_with("avc") {
        "H.264".into()
    } else if c.starts_with("av01") {
        "AV1".into()
    } else if c.starts_with("hvc") || c.starts_with("hev") {
        "H.265".into()
    } else {
        c.split('.').next().unwrap_or("").to_uppercase()
    }
}

// ---- DASH manifest (one BaseURL per Representation, no segments)

#[derive(Debug, Clone)]
struct Rep {
    url: String,
    width: i64,
    height: i64,
    bandwidth: i64,
    codecs: String,
}

impl Rep {
    /// The smaller side: "1080p" for a 1080x1920 portrait reel.
    fn short(&self) -> i64 {
        self.width.min(self.height)
    }
}

#[derive(Debug, Default)]
struct Dash {
    /// Best first, one per resolution.
    video: Vec<Rep>,
    audio: String,
    audio_bandwidth: i64,
    duration: f64,
}

static RE_REP: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?s)<Representation\b([^>]*)>(.*?)</Representation>"));
static RE_ATTR: LazyLock<Regex> = LazyLock::new(|| re(r#"([A-Za-z0-9_]+)="([^"]*)""#));
static RE_BASE_URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<BaseURL>(.*?)</BaseURL>"));
static RE_DURATION: LazyLock<Regex> =
    LazyLock::new(|| re(r#"mediaPresentationDuration="PT(?:([0-9]+)H)?(?:([0-9]+)M)?([0-9.]+)S""#));

fn parse_dash(m: &str) -> Dash {
    let mut d = Dash::default();
    if m.is_empty() {
        return d;
    }
    if let Some(dm) = RE_DURATION.captures(m) {
        let num = |i: usize| {
            dm.get(i)
                .and_then(|g| g.as_str().parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        d.duration = num(1) * 3600.0 + num(2) * 60.0 + num(3);
    }
    let mut best: BTreeMap<i64, Rep> = BTreeMap::new();
    for rm in RE_REP.captures_iter(m) {
        let a: BTreeMap<&str, &str> = RE_ATTR
            .captures_iter(rm.get(1).map_or("", |g| g.as_str()))
            .map(|kv| (kv.get(1).unwrap().as_str(), kv.get(2).unwrap().as_str()))
            .collect();
        let get = |k: &str| a.get(k).copied().unwrap_or("");
        let Some(bu) = RE_BASE_URL.captures(rm.get(2).map_or("", |g| g.as_str())) else {
            continue;
        };
        let mut r = Rep {
            url: unescape_html(bu[1].trim()),
            codecs: get("codecs").to_string(),
            width: get("width").parse().unwrap_or(0),
            height: get("height").parse().unwrap_or(0),
            bandwidth: get("bandwidth").parse().unwrap_or(0),
        };
        // Instagram labels renditions (FBQualityLabel="720p") but reports
        // the source dimensions; the label is the real resolution.
        let q = get("FBQualityLabel");
        let q = q.strip_suffix('p').unwrap_or(q);
        if let Ok(n) = q.parse::<i64>()
            && n > 0
        {
            if r.width <= r.height {
                r.height = r.height * n / r.width.max(1);
                r.width = n;
            } else {
                r.width = r.width * n / r.height.max(1);
                r.height = n;
            }
        }
        let mime = get("mimeType");
        if mime.starts_with("audio") {
            if r.bandwidth > d.audio_bandwidth || d.audio.is_empty() {
                d.audio_bandwidth = r.bandwidth;
                d.audio = r.url;
            }
        } else if mime.starts_with("video") {
            let k = r.short();
            if best.get(&k).is_none_or(|b| r.bandwidth > b.bandwidth) {
                best.insert(k, r);
            }
        }
    }
    d.video = best.into_values().rev().collect();
    d
}

/// The HTML entities a manifest URL can carry.
fn unescape_html(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.find(';').filter(|&e| e <= 10);
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|n| {
                    let v = match n.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok(),
                        None => n.parse().ok(),
                    };
                    v.and_then(char::from_u32)
                }),
            };
            ch.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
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

// ---- fetching (the server side; clients run the request themselves)

/// Desktop Chrome's User-Agent: Instagram and Threads serve their post data
/// to a desktop browser.
pub const DESKTOP_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

/// Largest page or answer read.
const MAX_PAGE: u64 = 12 << 20;

/// The headers of a browser navigation to a page.
pub(crate) fn browser_headers() -> Headers {
    let mut h = Headers::new();
    h.user_agent = DESKTOP_UA.into();
    for (k, v) in [
        (
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        ),
        ("Accept-Language", "en-US,en;q=0.9"),
        ("Sec-Fetch-Mode", "navigate"),
        ("Sec-Fetch-Dest", "document"),
        ("Sec-Fetch-Site", "none"),
        ("Sec-Fetch-User", "?1"),
        ("Upgrade-Insecure-Requests", "1"),
        (
            "sec-ch-ua",
            r#""Chromium";v="140", "Not=A?Brand";v="24", "Google Chrome";v="140""#,
        ),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", r#""Linux""#),
    ] {
        h.set(k, v);
    }
    h
}

/// A page body, its final URL and the cookies the site set.
type Page = (Vec<u8>, String, Vec<(String, String)>);

/// GETs a page as a browser would: the body, the final URL (after
/// redirects) and the cookies the site set (`name=value` pairs).
pub(crate) fn fetch_page(url: &str) -> crate::Result<Page> {
    let mut resp = net::get(url, &browser_headers())?;
    let final_url = resp.get_uri().to_string();
    let cookies = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(set_cookie_pair)
        .collect();
    let body = net::read_body(&mut resp, MAX_PAGE, url)?;
    Ok((body, final_url, cookies))
}

/// The `name=value` of a `Set-Cookie` header.
fn set_cookie_pair(v: &str) -> Option<(String, String)> {
    let (name, value) = v.split(';').next()?.split_once('=')?;
    let name = name.trim();
    (!name.is_empty()).then(|| (name.to_string(), value.trim().to_string()))
}

static RE_LSD: LazyLock<Regex> = LazyLock::new(|| re(r#""LSD",\[\],\{"token":"([^"]+)""#));

/// The page's `LSD` token (empty when absent).
fn find_lsd(html: &str) -> String {
    RE_LSD
        .captures(html)
        .map_or_else(String::new, |m| m[1].to_string())
}

/// The page preloads the query with its current id (Instagram rotates it);
/// `fallback` is used when the page has none.
fn find_doc_id(html: &str, friendly_name: &str, fallback: &str) -> String {
    let pattern = format!(
        r#""queryID":"([0-9]+)","variables":\{{[^}}]*\}},"queryName":"{}""#,
        regex::escape(friendly_name)
    );
    Regex::new(&pattern)
        .ok()
        .and_then(|r| r.captures(html).map(|m| m[1].to_string()))
        .unwrap_or_else(|| fallback.to_string())
}

/// Runs Instagram's logged-out post query (what instagram.com does for
/// visitors) and returns the raw answer for [`parse`].
///
/// Opens the post page first (for the `LSD` token, the current query id and
/// the cookies, which are sent back like a browser's cookie jar would), then
/// POSTs the GraphQL form. Only for `kind == "post"` queries (see
/// [`new_query`]).
pub fn fetch_public(q: &Query) -> crate::Result<Vec<u8>> {
    let (page, _, mut cookies) = fetch_page(&q.referer).context("Instagram page")?;
    let html = String::from_utf8_lossy(&page);
    let lsd = find_lsd(&html);
    let doc_id = find_doc_id(&html, &q.friendly_name, &q.doc_id);
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("lsd", &lsd)
        .append_pair("fb_api_caller_class", "RelayModern")
        .append_pair("fb_api_req_friendly_name", &q.friendly_name)
        .append_pair("server_timestamps", "true")
        .append_pair("variables", &q.variables)
        .append_pair("doc_id", &doc_id)
        .finish();
    // Later cookies replace earlier ones of the same name; an empty value
    // deletes it.
    let mut jar: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in cookies.drain(..) {
        if v.is_empty() {
            jar.remove(&k);
        } else {
            jar.insert(k, v);
        }
    }
    let csrf = jar.get("csrftoken").cloned().unwrap_or_default();

    let mut h = Headers::new().with_referer(q.referer.clone());
    h.user_agent = DESKTOP_UA.into();
    h.cookie = jar
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    for (k, v) in [
        ("Accept", "*/*"),
        ("X-IG-App-ID", q.app_id.as_str()),
        ("X-FB-LSD", lsd.as_str()),
        ("X-ASBD-ID", "129477"),
        ("X-FB-Friendly-Name", q.friendly_name.as_str()),
        ("X-CSRFToken", csrf.as_str()),
        ("Origin", "https://www.instagram.com"),
        ("Sec-Fetch-Site", "same-origin"),
        ("Sec-Fetch-Mode", "cors"),
        ("Sec-Fetch-Dest", "empty"),
    ] {
        h.set(k, v);
    }
    let url = "https://www.instagram.com/api/graphql";
    let agent = net::agent();
    let mut req = agent
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded");
    for (k, v) in h.resolve(url) {
        req = req.header(k.as_str(), v.as_str());
    }
    let mut resp = req
        .send(form.as_bytes())
        .map_err(|e| Error::from(e).context("Instagram query"))?;
    let status = resp.status().as_u16();
    let body = net::read_body(&mut resp, MAX_PAGE, url)?;
    // Instagram answers errors (rate limits, gated posts) with a JSON body
    // that Parse turns into a precise error.
    let is_json = String::from_utf8_lossy(&body).trim().starts_with('{');
    if !(200..300).contains(&status) && !is_json {
        return Err(Error::Http(crate::error::HttpError {
            status,
            url: url.to_string(),
        }));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn fixture(name: &str) -> Vec<u8> {
        let p = format!("{}/testdata/instagram/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
    }

    #[test]
    fn shortcode_and_id() {
        for (u, want) in [
            ("https://www.instagram.com/p/DeC7YkZJsF0/", "DeC7YkZJsF0"),
            (
                "https://www.instagram.com/reels/Dd97r5jMhUj/",
                "Dd97r5jMhUj",
            ),
            (
                "https://instagram.com/reel/Abc_def-123/?igsh=xyz",
                "Abc_def-123",
            ),
            (
                "https://www.instagram.com/someuser/p/DeC7YkZJsF0/",
                "DeC7YkZJsF0",
            ),
        ] {
            assert_eq!(shortcode(u).as_deref(), Ok(want), "{u}");
        }
        assert_eq!(
            shortcode("https://www.instagram.com/stories/user/123/"),
            Err(InstaError::NotPost)
        );
        // Values confirmed by Instagram's response ("pk").
        assert_eq!(media_id("DeC7YkZJsF0"), "4000020592146694516");
        assert_eq!(media_id("Ddcpb5hJAte"), "3989245607035538270");
    }

    #[test]
    fn parse_reel() {
        let r = parse(&fixture("DeC7YkZJsF0.json"), "").unwrap();
        assert!(r.title.starts_with("@example_store"), "{}", r.title);
        assert!(!r.thumbnail.is_empty());
        assert_eq!(r.extractor, "instagram");
        let first = &r.options[0];
        assert_eq!(first.kind, Kind::Merge);
        assert_eq!(first.height, 1440);
        assert!(first.audio_url.is_some());
        assert!(first.duration >= 23.0);
        assert_eq!(r.audio_options.len(), 2);
        assert_eq!(r.audio_options[0].audio_quality, Some(AudioQuality::Copy));
        assert!(r.music.as_ref().unwrap().duration >= 23.0);
        let last = r.options.last().unwrap();
        assert_eq!(last.kind, Kind::Mp4);
        assert!(last.label.contains("H.264"));
        for (i, o) in r.options.iter().enumerate() {
            assert_eq!(o.id, format!("i{i}"));
            assert_eq!(o.source, "instagram");
            assert_eq!(o.group, r.page_url);
        }
    }

    #[test]
    fn parse_photo() {
        let r = parse(&fixture("Ddcpb5hJAte.json"), "").unwrap();
        assert_eq!(r.options.len(), 1);
        assert_eq!(r.options[0].kind, Kind::Image);
        assert_eq!(r.options[0].label, "Photo · 1720×2293");
        assert_eq!(r.options[0].size, None);
        assert!(r.music.is_none());
    }

    #[test]
    fn parse_unavailable() {
        let e = parse(
            br#"{"data":{"xig_polaris_media":null},"extensions":{"is_final":true}}"#,
            "",
        )
        .unwrap_err();
        assert_eq!(e, InstaError::Unavailable);
        assert!(parse(b"<!DOCTYPE html><html>", "").is_err());
    }

    #[test]
    fn parse_carousel() {
        let body = r#"{"data":{"xig_polaris_media":{"if_not_gated_logged_out":{
          "media_type":8,"code":"CAR","user":{"username":"u"},
          "image_versions2":{"candidates":[{"url":"https://cdn/cover.jpg"}]},
          "carousel_media":[
            {"media_type":1,"original_width":1080,"original_height":1350,
             "image_versions2":{"candidates":[{"url":"https://cdn/1.jpg","width":1080,"height":1350}]}},
            {"media_type":2,"original_width":720,"original_height":1280,
             "image_versions2":{"candidates":[{"url":"https://cdn/2t.jpg"}]},
             "video_versions":[{"url":"https://cdn/2.mp4","type":101}]}
          ]}}}}"#;
        let r = parse(body.as_bytes(), "").unwrap();
        assert_eq!(r.options.len(), 2);
        let (a, b) = (&r.options[0], &r.options[1]);
        assert_eq!((a.item, a.item_count, a.kind), (1, 2, Kind::Image));
        assert_eq!(a.item_thumb.as_deref(), Some("https://cdn/1.jpg"));
        assert_eq!((b.item, b.kind), (2, Kind::Mp4));
        assert_eq!(b.item_thumb.as_deref(), Some("https://cdn/2t.jpg"));
        assert!(b.label.starts_with("2/2 · "));
        assert_eq!(r.page_url, "https://www.instagram.com/p/CAR/");
    }

    #[test]
    fn story_and_logged_in() {
        let q =
            new_query("https://www.instagram.com/stories/someone.br/3400000000000000001/?igsh=x")
                .unwrap();
        assert_eq!(q.kind, "story");
        assert_eq!(q.username, "someone.br");
        assert_eq!(q.story_pk, "3400000000000000001");
        let q = new_query("https://www.instagram.com/reel/DeC7YkZJsF0/?stkn=abc").unwrap();
        assert_eq!(
            (q.kind.as_str(), q.media_id.as_str()),
            ("post", "4000020592146694516")
        );
        let q = new_query("https://www.instagram.com/stories/imkamy_what/4043496780166006225/")
            .unwrap();
        assert_eq!(q.username, "imkamy_what");
        assert_eq!(q.story_pk, "4043496780166006225");
        assert_eq!(q.media_id, q.story_pk);

        // One story through the media info API.
        let info = r#"{"items":[{"pk":"3400000000000000001","id":"3400000000000000001_123","media_type":2,"user":{"username":"someone.br"},
          "image_versions2":{"candidates":[{"url":"https://cdn/b.jpg"}]},"video_versions":[{"url":"https://cdn/b.mp4"}]}],"status":"ok"}"#;
        let r = parse(info.as_bytes(), "3400000000000000001").unwrap();
        assert_eq!(r.options[0].url, "https://cdn/b.mp4");
        assert_eq!(
            r.page_url,
            "https://www.instagram.com/stories/someone.br/3400000000000000001/"
        );
        assert_eq!(r.title, "@someone.br - Story");
        assert_eq!(
            parse(
                br#"{"status":"fail","message":"story_list_unavailable"}"#,
                ""
            )
            .unwrap_err(),
            InstaError::StoryList
        );
        let q = new_query("https://www.instagram.com/stories/someone.br/").unwrap();
        assert_eq!((q.kind.as_str(), q.story_pk.as_str()), ("story", ""));
        let q =
            new_query("https://www.instagram.com/stories/highlights/17912345678901234/").unwrap();
        assert_eq!(q.kind, "story");
        assert_eq!(q.reel_id, "highlight:17912345678901234");
        assert_eq!(q.username, "");

        let stories = r#"{"reels":{"123":{"items":[
          {"pk":3400000000000000000,"id":"3400000000000000000_123","media_type":1,"user":{"username":"someone.br"},
           "image_versions2":{"candidates":[{"url":"https://cdn/a.jpg","width":1080,"height":1920}]}},
          {"pk":"3400000000000000001","id":"3400000000000000001_123","media_type":2,"user":{"username":"someone.br"},
           "image_versions2":{"candidates":[{"url":"https://cdn/b.jpg"}]},"video_versions":[{"url":"https://cdn/b.mp4"}]}]}}}"#;
        // A linked story: every story to pick from, the linked one ticked.
        let r = parse(stories.as_bytes(), "3400000000000000001").unwrap();
        assert_eq!(r.options.len(), 2);
        assert_eq!(r.options[1].url, "https://cdn/b.mp4");
        assert!(r.pick_items);
        assert_eq!(r.focus_item, 2);
        assert!(r.title.ends_with(" - Story"));
        assert_eq!(
            r.page_url,
            "https://www.instagram.com/stories/someone.br/3400000000000000001/"
        );
        // An expired one: the current stories, none ticked.
        let e = parse(stories.as_bytes(), "999").unwrap();
        assert_eq!(e.options.len(), 2);
        assert!(e.pick_items);
        assert_eq!(e.focus_item, 0);
        assert_eq!(e.page_url, "https://www.instagram.com/stories/someone.br/");
        // Story pages name the user on the reel only.
        let page = r#"{"reels_media":[{"id":"123","user":{"username":"someone.br"},"items":[
          {"pk":"7","id":"7_123","media_type":1,"image_versions2":{"candidates":[{"url":"https://cdn/o.jpg"}]}},
          {"pk":"8","id":"8_123","media_type":1,"image_versions2":{"candidates":[{"url":"https://cdn/p.jpg"}]}}]}],"status":"ok"}"#;
        let r = parse(page.as_bytes(), "8").unwrap();
        assert_eq!(r.title, "@someone.br - Story");
        assert_eq!(r.focus_item, 2);
        assert_eq!(
            r.page_url,
            "https://www.instagram.com/stories/someone.br/8/"
        );
        let one = r#"{"reels_media":[{"id":"123","items":[{"pk":"7","id":"7_123","media_type":1,"user":{"username":"someone.br"},
          "image_versions2":{"candidates":[{"url":"https://cdn/o.jpg"}]}}]}]}"#;
        assert!(matches!(
            parse(one.as_bytes(), "999"),
            Err(InstaError::NotFound(_))
        ));

        // No story in the link: every current story, one item each.
        let all = parse(stories.as_bytes(), "").unwrap();
        assert_eq!(all.options.len(), 2);
        assert_eq!(all.options[0].item, 1);
        assert_eq!(all.options[1].item_count, 2);
        assert!(all.pick_items);
        assert_eq!(all.focus_item, 0);
        assert_eq!(all.options[1].url, "https://cdn/b.mp4");
        assert_eq!(
            all.page_url,
            "https://www.instagram.com/stories/someone.br/"
        );
        assert!(matches!(
            parse(br#"{"reels":{},"status":"ok"}"#, ""),
            Err(InstaError::NotFound(_))
        ));
        // Highlights, and the "reels_media" list form.
        let hl = r#"{"reels_media":[{"id":"highlight:179","title":"Trip","items":[
          {"pk":"5","id":"5_123","media_type":1,"user":{"username":"someone.br"},"original_width":1080,"original_height":1920,
           "image_versions2":{"candidates":[{"url":"https://cdn/h.jpg"}]}}]}],"status":"ok"}"#;
        let h = parse(hl.as_bytes(), "").unwrap();
        assert_eq!(h.options.len(), 1);
        assert_eq!(h.options[0].kind, Kind::Image);
        assert_eq!(
            h.page_url,
            "https://www.instagram.com/stories/highlights/179/"
        );
        assert_eq!(h.title, "@someone.br - Trip");

        let items = r#"{"items":[{"pk":"1","code":"ABC","media_type":1,"user":{"username":"u"},"original_width":1080,"original_height":1080,
          "image_versions2":{"candidates":[{"url":"https://cdn/p.jpg"}]}}],"status":"ok"}"#;
        assert_eq!(
            parse(items.as_bytes(), "").unwrap().options[0].kind,
            Kind::Image
        );
        let e = parse(br#"{"message":"login_required","status":"fail"}"#, "").unwrap_err();
        assert_eq!(e.code(), "login");
        let e = parse(
            br#"{"message":"Media not found or unavailable","status":"fail"}"#,
            "",
        )
        .unwrap_err();
        assert_eq!(e.code(), "notfound");
        let e = parse(br#"{"data":{"xig_polaris_media":null}}"#, "").unwrap_err();
        assert_eq!(e.code(), "unavailable");
    }

    #[test]
    fn error_codes_survive_conversion() {
        for (e, want) in [
            (InstaError::Unavailable, "unavailable"),
            (InstaError::LoginRequired, "login"),
            (InstaError::NotFound(String::new()), "notfound"),
            (InstaError::NotFound("detail".into()), "notfound"),
            (InstaError::NoMedia, "nomedia"),
            (InstaError::StoryList, ""),
            (InstaError::NotPost, ""),
            (InstaError::Failed("x".into()), ""),
        ] {
            assert_eq!(e.code(), want);
            let err: Error = e.clone().into();
            assert_eq!(code(&err), want, "{e}");
        }
        let err: Error = InstaError::LoginRequired.into();
        assert_eq!(err.code(), ErrorCode::LoginRequired);
        assert!(!err.to_string().contains('\u{2014}'));
        assert_eq!(code(&Error::msg("x")), "");
    }

    #[test]
    fn query_json_matches_go() {
        let q = new_query("https://www.instagram.com/p/DeC7YkZJsF0/").unwrap();
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(v["kind"], "post");
        assert_eq!(v["mediaId"], "4000020592146694516");
        assert_eq!(v["shortcode"], "DeC7YkZJsF0");
        assert_eq!(v["appId"], APP_ID);
        assert_eq!(v["docId"], DOC_ID);
        assert_eq!(v["friendlyName"], FRIENDLY_NAME);
        assert_eq!(v["variables"], r#"{"media_id":"4000020592146694516"}"#);
        assert_eq!(v["referer"], "https://www.instagram.com/p/DeC7YkZJsF0/");
        assert!(
            v.get("username").is_none() && v.get("storyPk").is_none() && v.get("reelId").is_none()
        );
        // A story query keeps shortcode, docId and friendlyName as empty strings.
        let s = serde_json::to_value(new_query("https://www.instagram.com/stories/a.b/").unwrap())
            .unwrap();
        assert_eq!(s["shortcode"], "");
        assert_eq!(s["docId"], "");
        assert_eq!(s["username"], "a.b");
        assert!(s.get("mediaId").is_none());
        let back: Query = serde_json::from_value(v).unwrap();
        assert_eq!(back, q);
    }

    #[test]
    fn result_json_matches_go() {
        let r = parse(&fixture("DeC7YkZJsF0.json"), "").unwrap();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["extractor"], "instagram");
        assert!(v["uploader"].as_str().is_some_and(|u| !u.is_empty()));
        assert_eq!(v["audioOptions"][0]["audioFormat"], "m4a");
        assert_eq!(v["audioOptions"][0]["audioQuality"], "copy");
        assert_eq!(v["audioOptions"][1]["audioQuality"], "v0");
        assert!(v["music"]["duration"].as_f64().unwrap() > 23.0);
        assert_eq!(v["options"][0]["kind"], "merge");
        assert!(v["options"][0]["audioUrl"].is_string());
    }

    #[test]
    fn dash_and_helpers() {
        let m = r#"<MPD mediaPresentationDuration="PT1M5.5S"><Representation mimeType="video/mp4" codecs="avc1.4d401f" width="1080" height="1920" bandwidth="900" FBQualityLabel="720p"><BaseURL>https://v/720?a=1&amp;b=2</BaseURL></Representation><Representation mimeType="audio/mp4" bandwidth="64000"><BaseURL>https://a/x</BaseURL></Representation></MPD>"#;
        let d = parse_dash(m);
        assert_eq!(d.duration, 65.5);
        assert_eq!(d.audio, "https://a/x");
        assert_eq!(d.video.len(), 1);
        assert_eq!(d.video[0].url, "https://v/720?a=1&b=2");
        assert_eq!(d.video[0].short(), 720);
        assert_eq!(codec_name("vp09.00"), "VP9");
        assert_eq!(codec_name("mp4a.40"), "MP4A");
        assert_eq!(size_of(0, 5.0), None);
        assert_eq!(size_of(8000, 2.0), Some(2000));
        assert_eq!(
            unescape_html("a&amp;b&#38;c&#x26;d&bogus;e&"),
            "a&b&c&d&bogus;e&"
        );
    }

    #[test]
    fn title_truncates_and_falls_back() {
        let long = "x".repeat(100);
        let body = format!(
            r#"{{"items":[{{"code":"ABC","media_type":1,"user":{{"username":"u"}},"caption":{{"text":"{long}\nsecond"}},
            "image_versions2":{{"candidates":[{{"url":"https://cdn/p.jpg"}}]}}}}]}}"#
        );
        let r = parse(body.as_bytes(), "").unwrap();
        assert_eq!(r.title, format!("@u - {}…", "x".repeat(79)));
        let r = parse(
            br#"{"items":[{"media_type":1,"image_versions2":{"candidates":[{"url":"https://cdn/p.jpg"}]}}]}"#,
            "",
        )
        .unwrap();
        assert_eq!(r.title, "Instagram");
    }

    #[test]
    fn fetch_helpers() {
        assert_eq!(
            set_cookie_pair("csrftoken=abc123; Path=/; Secure"),
            Some(("csrftoken".into(), "abc123".into()))
        );
        assert_eq!(set_cookie_pair("junk"), None);
        assert_eq!(find_lsd(r#"x"LSD",[],{"token":"AVq1"},3"#), "AVq1");
        assert_eq!(find_lsd("nothing"), "");
        let html =
            format!(r#"{{"queryID":"777","variables":{{"a":1}},"queryName":"{FRIENDLY_NAME}"}}"#);
        assert_eq!(find_doc_id(&html, FRIENDLY_NAME, DOC_ID), "777");
        assert_eq!(find_doc_id("x", FRIENDLY_NAME, DOC_ID), DOC_ID);
        let h = browser_headers();
        assert_eq!(h.user_agent, DESKTOP_UA);
    }
}
