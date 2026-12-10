//! The extraction engine: takes a shared link and returns its download
//! options, choosing the extractor the way the Android app and the web
//! backend do (port of the web backend's `engine` package):
//!
//! * Spotify, Deezer, Apple Music: read the track, find the same recording
//!   on YouTube Music (same duration, within 5 s), offer its audio;
//! * Instagram: the site's own logged-out post query, yt-dlp as fallback;
//! * Threads: the post data the page embeds, then yt-dlp and the page scan;
//! * other known platforms: yt-dlp, then the page scan if unsupported;
//! * any other page: the page scan and yt-dlp together.
//!
//! [`Engine::extract`] blocks (network and child processes); servers call
//! it from a blocking pool. An extraction failure is not an `Err`: it comes
//! back in [`Extracted::error`] and [`Extracted::error_code`], as in the web
//! API's answer.
//!
//! ```no_run
//! use dvcore::{CancelToken, engine::Engine, ytdlp::YtDlp};
//! let engine = Engine::new(Some(YtDlp::new("yt-dlp")));
//! let r = engine.extract("https://youtu.be/xyz", &CancelToken::new())?;
//! match r.error_code {
//!     None => println!("{} options", r.options.len()),
//!     Some(code) => println!("{code}: {}", r.error),
//! }
//! # Ok::<(), dvcore::Error>(())
//! ```

mod url;

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use self::url::{BAD_URL, detect_platform, parse_url, prefers_audio};
pub use crate::link::Platform;

use crate::cancel::CancelToken;
use crate::error::{CancelReason, Error, ErrorCode, Result};
use crate::instagram::{self, threads};
use crate::model::{ExtractResult, MediaOption, Skipped};
use crate::music::{self, Basic, Meta};
use crate::scan;
use crate::tweet::{self, Tweet};
use crate::ytdlp::{self, YtDlp};

/// The view a link opens in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Video (and photo) options first.
    #[default]
    Video,
    /// Audio-only options first (music links).
    Audio,
}

/// What a link offers (the web API's extraction answer, same JSON).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Extracted {
    /// The link, normalized.
    pub url: String,
    /// The canonical page (yt-dlp's `webpage_url` when known).
    pub page_url: String,
    /// The platform of the link.
    pub platform: Option<Platform>,
    /// Its display name ("YouTube", "Link").
    pub platform_label: String,
    /// Who answered: `ytdlp`, `instagram`, `threads`, `scan` or `music`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub extractor: String,
    /// Title.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Thumbnail URL.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub thumbnail: String,
    /// The account that posted it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub uploader: String,
    /// The suggested view.
    pub mode: Mode,
    /// Video and photo options, best first.
    pub options: Vec<MediaOption>,
    /// Audio-only options.
    pub audio_options: Vec<MediaOption>,
    /// Candidates of the page scan that could not be used.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Skipped>,
    /// What the extractor knows about the song (input of
    /// [`music::resolve`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music: Option<Basic>,
    /// The track read from a Spotify/Deezer/Apple Music link; it overrides
    /// the matched recording's tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_meta: Option<Meta>,
    /// Carousels whose items the user picks (Instagram stories).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pick_items: bool,
    /// The linked item (1-based) of a `pick_items` carousel.
    #[serde(skip_serializing_if = "is_zero")]
    pub focus_item: u32,
    /// Why there are no options (a message for people).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// The stable code of `error`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn first_non_empty(a: &str, b: &str) -> String {
    if a.trim().is_empty() {
        b.to_string()
    } else {
        a.to_string()
    }
}

impl Extracted {
    fn new(url: &str, p: Platform) -> Self {
        Extracted {
            url: url.to_string(),
            page_url: url.to_string(),
            platform: Some(p),
            platform_label: p.label().to_string(),
            ..Default::default()
        }
    }

    /// True when the link offers something.
    pub fn has_options(&self) -> bool {
        !self.options.is_empty() || !self.audio_options.is_empty()
    }

    /// The answer as an [`Error::Extract`] when it has no options.
    pub fn into_result(self) -> Result<Extracted> {
        match self.error_code {
            Some(code) if !self.has_options() => Err(Error::Extract {
                code,
                message: self.error,
                unsupported: code == ErrorCode::Unsupported,
            }),
            _ => Ok(self),
        }
    }

    /// Records a failure unless options were already found.
    fn fail(&mut self, code: ErrorCode, msg: impl Into<String>) {
        if !self.has_options() {
            self.error_code = Some(code);
            self.error = msg.into();
        }
    }

    /// Adds another extraction's options; its metadata wins (yt-dlp has the
    /// real title and an HD thumbnail).
    fn merge_from(&mut self, o: Extracted) {
        if o.has_options() {
            if !o.title.is_empty() {
                self.title = o.title.clone();
            }
            if !o.thumbnail.is_empty() {
                self.thumbnail = o.thumbnail.clone();
            }
            if self.extractor.is_empty() || self.options.is_empty() {
                self.extractor = o.extractor.clone();
            }
            if o.music.is_some() {
                self.music = o.music.clone();
            }
            if !o.uploader.is_empty() {
                self.uploader = o.uploader.clone();
            }
        }
        self.options.extend(o.options);
        self.audio_options.extend(o.audio_options);
        if self.error_code.is_none() && !self.has_options() {
            self.error = o.error;
            self.error_code = o.error_code;
        }
    }

    /// Dedupes and sorts the options and settles mode and error.
    fn finish(&mut self) {
        dedupe(&mut self.options);
        dedupe(&mut self.audio_options);
        // Carousel order, real videos first, then resolution, bitrate and
        // size; best first.
        self.options.sort_by(|a, b| {
            a.item
                .cmp(&b.item)
                .then(a.small.cmp(&b.small))
                .then(b.height.cmp(&a.height))
                .then(b.bandwidth.cmp(&a.bandwidth))
                .then(size_key(b).cmp(&size_key(a)))
        });
        if self.options.is_empty() && !self.audio_options.is_empty() {
            self.mode = Mode::Audio;
        }
        if self.audio_options.is_empty() {
            self.mode = Mode::Video;
        }
        if self.has_options() {
            self.error.clear();
            self.error_code = None;
        } else if self.error_code.is_none() {
            self.error_code = Some(ErrorCode::Unsupported);
            self.error = "No downloadable video, audio or photo was found at this link.".into();
        }
    }

    /// Takes an extractor's answer (Instagram, Threads).
    fn apply(&mut self, res: ExtractResult, extractor: &str) {
        self.extractor = extractor.into();
        self.page_url = first_non_empty(&res.page_url, &self.page_url);
        self.title = first_non_empty(&res.title, &self.title);
        self.thumbnail = first_non_empty(&res.thumbnail, &self.thumbnail);
        self.uploader = res.uploader;
        if let Some(m) = res.music.filter(|m| m.duration > 0.0) {
            self.music = Some(m);
        }
        self.pick_items |= res.pick_items;
        if res.focus_item > 0 {
            self.focus_item = res.focus_item;
        }
        self.options.extend(res.options);
        self.audio_options.extend(res.audio_options);
        self.skipped.extend(res.skipped);
    }
}

fn size_key(o: &MediaOption) -> i128 {
    o.size.map_or(-1, i128::from)
}

fn dedupe(opts: &mut Vec<MediaOption>) {
    let mut seen = std::collections::HashSet::new();
    opts.retain(|o| seen.insert(o.dedupe_key()));
}

/// Extracts links. Share one engine (`Arc<Engine>`) between requests: it
/// holds the yt-dlp process limit and the X post cache.
pub struct Engine {
    /// yt-dlp; `None` where it cannot run (the page scan and the dedicated
    /// extractors still work).
    pub ytdlp: Option<YtDlp>,
    /// Longest extraction (several yt-dlp runs for music links).
    pub timeout: Duration,
    tweets: tweet::Client,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("ytdlp", &self.ytdlp)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// An engine with a 3 minute extraction timeout.
    pub fn new(ytdlp: Option<YtDlp>) -> Self {
        Engine {
            ytdlp,
            timeout: Duration::from_secs(180),
            tweets: tweet::Client::new(),
        }
    }

    /// Returns the download options of a link.
    ///
    /// `Err` only for invalid input ([`Error::Invalid`], see [`parse_url`])
    /// or when `cancel` stops it; extraction failures come back in
    /// [`Extracted::error_code`] (see [`Extracted::into_result`]).
    pub fn extract(&self, raw: &str, cancel: &CancelToken) -> Result<Extracted> {
        let u = parse_url(raw)?;
        let p = detect_platform(&u);
        let mut r = Extracted::new(u.as_str(), p);
        if prefers_audio(&u, p) {
            r.mode = Mode::Audio;
        }
        let c = cancel.child_with_timeout(self.timeout);
        if let Err(e) = self.run(&mut r, p, &c) {
            match e.cancel_reason() {
                Some(CancelReason::Timeout) if !cancel.is_canceled() => {
                    r.fail(
                        ErrorCode::Failed,
                        "The extraction took too long. Try again later.",
                    );
                }
                Some(_) => return Err(e),
                None => r.fail(e.code(), e.to_string()),
            }
        }
        r.finish();
        Ok(r)
    }

    fn run(&self, r: &mut Extracted, p: Platform, c: &CancelToken) -> Result<()> {
        let url = r.url.clone();
        match p {
            _ if p.is_music_service() => self.music_link(r, c)?,
            Platform::Instagram => {
                if !self.instagram(r) {
                    self.ytdlp(r, &url, 0.0, c)?;
                }
            }
            Platform::Threads => {
                // Login wall or a profile link: yt-dlp, then the page scan.
                if !self.threads(r)
                    && !self.ytdlp(r, &url, 0.0, c)?.0
                    && r.error_code != Some(ErrorCode::LoginRequired)
                {
                    self.scan(r, c)?;
                }
            }
            Platform::Generic => {
                // yt-dlp knows thousands of sites and embedded players, the
                // scan finds plain <video> / HLS / MP4 links. Run both.
                let mut yr = Extracted::new(&url, p);
                yr.mode = r.mode;
                let (y, s) = std::thread::scope(|s| {
                    let h = s.spawn(|| self.ytdlp(&mut yr, &url, 0.0, c));
                    let sc = self.scan(r, c);
                    (
                        h.join()
                            .unwrap_or_else(|_| Err(Error::msg("yt-dlp thread panicked"))),
                        sc,
                    )
                });
                y?;
                s?;
                r.merge_from(yr);
            }
            _ => {
                let (ok, unsupported) = self.ytdlp(r, &url, 0.0, c)?;
                if !ok && unsupported {
                    self.scan(r, c)?;
                }
            }
        }
        Ok(())
    }

    /// Runs yt-dlp and merges its options. `want_duration > 0` rejects a
    /// recording of another length (music matching). Returns (success,
    /// yt-dlp does not support the link).
    fn ytdlp(
        &self,
        r: &mut Extracted,
        link: &str,
        want_duration: f64,
        c: &CancelToken,
    ) -> Result<(bool, bool)> {
        let Some(yt) = &self.ytdlp else {
            r.fail(ErrorCode::Failed, "yt-dlp is not available.");
            return Ok((false, true));
        };
        let run = yt.info(link, c)?;
        if !run.success() {
            let unsupported = ytdlp::is_unsupported(&run.stderr);
            if !unsupported {
                r.fail(
                    ytdlp::classify(&run.stderr),
                    ytdlp::friendly_error(&run.stderr, &r.platform_label),
                );
            }
            return Ok((false, unsupported));
        }
        let info = match ytdlp::parse(&run.json) {
            Ok(i) => i,
            Err(e) => {
                r.fail(ErrorCode::Failed, e.to_string());
                return Ok((false, false));
            }
        };
        let res = match ytdlp::to_result(&info, r.mode == Mode::Audio) {
            Ok(res) => res,
            Err(e) => {
                let unsupported = matches!(
                    e,
                    Error::Extract {
                        unsupported: true,
                        ..
                    }
                );
                r.fail(ErrorCode::Failed, e.to_string());
                return Ok((false, unsupported));
            }
        };
        let basic = res.music.clone().unwrap_or_default();
        if want_duration > 0.0 && !music::duration_matches(want_duration, basic.duration) {
            return Ok((false, false));
        }
        r.extractor = "ytdlp".into();
        if r.link_meta.is_none() {
            // A music-service link keeps its own title and cover.
            r.title = first_non_empty(&info.title, &r.title);
            r.thumbnail = first_non_empty(&info.thumbnail, &r.thumbnail);
            if !info.webpage_url.is_empty() {
                r.page_url = info.webpage_url.clone();
            }
        }
        r.uploader = first_non_empty(&basic.uploader, &r.uploader);
        r.music = Some(basic);
        r.options.extend(res.options);
        r.audio_options.extend(res.audio_options);
        Ok((true, false))
    }

    /// The generic page scan (static HTML: `<video>`, og:video, JSON-LD,
    /// HLS/MP4 links, iframes).
    fn scan(&self, r: &mut Extracted, c: &CancelToken) -> Result<()> {
        let req = scan::Request {
            page_url: r.url.clone(),
            ..Default::default()
        };
        match scan::extract(&req, c) {
            Ok(res) => {
                if !res.options.is_empty() && r.extractor.is_empty() {
                    r.extractor = "scan".into();
                }
                r.title = first_non_empty(&r.title, &res.title);
                r.thumbnail = first_non_empty(&r.thumbnail, &res.thumbnail);
                r.options.extend(res.options);
                r.skipped.extend(res.skipped);
                Ok(())
            }
            Err(e) if e.is_canceled() => Err(e),
            Err(e) => {
                r.fail(ErrorCode::Unsupported, e.to_string());
                Ok(())
            }
        }
    }

    /// Spotify/Deezer/Apple Music: read the track, search YouTube Music and
    /// take the first candidate whose duration matches.
    fn music_link(&self, r: &mut Extracted, c: &CancelToken) -> Result<()> {
        r.mode = Mode::Audio;
        let m = match music::from_link(&r.url) {
            Ok(m) => m,
            Err(e) => {
                r.fail(ErrorCode::Failed, e.to_string());
                return Ok(());
            }
        };
        r.title = m.file_name();
        r.thumbnail = m.cover_url.clone();
        r.link_meta = Some(m.clone());
        let Some(yt) = &self.ytdlp else {
            r.fail(ErrorCode::Failed, "yt-dlp is not available.");
            return Ok(());
        };
        let search = yt.search(&music::search_url(&m), c)?;
        if search.exit_code != 0 {
            r.fail(
                ErrorCode::Failed,
                format!(
                    "The YouTube Music search failed: {}",
                    ytdlp::last_line(&search.stderr)
                ),
            );
            return Ok(());
        }
        let cands = match music::candidates(&search.json, &m, 3) {
            Ok(cs) => cs,
            Err(e) => {
                r.fail(ErrorCode::MusicNoMatch, e.to_string());
                return Ok(());
            }
        };
        for cand in cands {
            if self.ytdlp(r, &cand, m.duration, c)?.0 {
                r.extractor = "music".into();
                return Ok(());
            }
        }
        r.fail(
            ErrorCode::MusicNoMatch,
            "Could not find this track (same duration) on YouTube Music.",
        );
        Ok(())
    }

    /// The public post query. Returns whether Instagram gave a definitive
    /// answer (else yt-dlp is tried).
    fn instagram(&self, r: &mut Extracted) -> bool {
        let Ok(q) = instagram::new_query(&r.url) else {
            return false; // profile link etc.
        };
        if q.kind == "story" {
            r.fail(
                ErrorCode::LoginRequired,
                "Instagram stories are only visible when signed in. The DownVid browser extension can read them with your own session.",
            );
            return true;
        }
        let Ok(body) = instagram::fetch_public(&q) else {
            return false;
        };
        match instagram::parse(&body, "") {
            Ok(res) => {
                r.apply(res, "instagram");
                true
            }
            Err(e) => match e.code() {
                "unavailable" | "login" => {
                    r.fail(
                        ErrorCode::LoginRequired,
                        "Instagram only shows this post to signed-in users (private account, age or sensitive content). The DownVid browser extension can read it with your own session.",
                    );
                    true
                }
                "notfound" => {
                    r.fail(ErrorCode::NotFound, e.to_string());
                    true
                }
                _ => false,
            },
        }
    }

    /// The post data embedded in the page. Returns whether Threads gave a
    /// definitive answer.
    fn threads(&self, r: &mut Extracted) -> bool {
        let Ok(q) = threads::new_threads_query(&r.url) else {
            return false;
        };
        match threads::fetch_page(&q) {
            Ok(res) => {
                r.apply(res, "threads");
                true
            }
            Err(e) => match instagram::code(&e) {
                "nomedia" => {
                    r.fail(ErrorCode::NoMedia, e.to_string());
                    true
                }
                "unavailable" => {
                    r.fail(
                        ErrorCode::LoginRequired,
                        "Threads only shows this post to signed-in users (restricted profile or content). The DownVid browser extension can read it with your own session.",
                    );
                    true
                }
                _ => false,
            },
        }
    }

    /// A post on X (text, media, quoted post), cached for the client's TTL.
    /// `input` is a post link or id.
    pub fn tweet(&self, input: &str) -> Result<Arc<Tweet>> {
        let id = tweet::parse_id(input)?;
        Ok(self.tweets.get(&id)?)
    }
}

/// Parses a raw Instagram answer fetched by a client with the user's
/// session (the browser extension, the Android WebView): the logged-out
/// GraphQL query, `/api/v1/media/{id}/info/` or the stories API
/// (`story_pk` selects the linked story).
pub fn parse_instagram(body: &[u8], story_pk: &str, page_url: &str) -> Result<Extracted> {
    let res = instagram::parse(body, story_pk)?;
    let mut r = Extracted::new(page_url, Platform::Instagram);
    r.apply(res, "instagram");
    r.finish();
    Ok(r)
}

/// Parses Threads page data sent by a client: `{"url","scripts"}`,
/// `{"url","html"}`, a JSON array of data-sjs scripts or the page's HTML.
pub fn parse_threads(body: &[u8], shortcode: &str, page_url: &str) -> Result<Extracted> {
    let res = threads::parse_threads(body, shortcode)?;
    let mut r = Extracted::new(page_url, Platform::Threads);
    r.apply(res, "threads");
    r.finish();
    Ok(r)
}

/// Resolves media URLs a client found in a page (the browser extension's
/// network sniffer, the app's WebView) into options.
pub fn probe(req: &scan::Request, cancel: &CancelToken) -> Result<Extracted> {
    let u = parse_url(&req.page_url)?;
    let p = detect_platform(&u);
    let mut req = req.clone();
    req.page_url = u.to_string();
    let mut r = Extracted::new(u.as_str(), p);
    match scan::extract(&req, cancel) {
        Ok(res) => {
            r.title = res.title;
            r.thumbnail = res.thumbnail;
            if !res.options.is_empty() {
                r.extractor = "scan".into();
            }
            r.options = res.options;
            r.skipped = res.skipped;
        }
        Err(e) if e.is_canceled() => return Err(e),
        Err(e) => r.fail(ErrorCode::Unsupported, e.to_string()),
    }
    r.finish();
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn opt(url: &str, height: u32, small: bool) -> MediaOption {
        let mut o = MediaOption::new(Kind::Mp4, url);
        o.height = height;
        o.small = small;
        o
    }

    // Go: TestFinish.
    #[test]
    fn finish_dedupes_sorts_and_settles() {
        let mut r = Extracted {
            mode: Mode::Audio,
            options: vec![
                opt("a", 720, false),
                opt("b", 1080, false),
                opt("b", 1080, false),
                opt("c", 2160, true),
            ],
            ..Default::default()
        };
        r.finish();
        let urls: Vec<&str> = r.options.iter().map(|o| o.url.as_str()).collect();
        assert_eq!(urls, ["b", "a", "c"]);
        assert_eq!(r.mode, Mode::Video, "no audio options: video mode");

        let mut empty = Extracted::default();
        empty.finish();
        assert_eq!(empty.error_code, Some(ErrorCode::Unsupported));
        let j = serde_json::to_value(&empty).unwrap();
        assert_eq!(j["options"], serde_json::json!([]));
        assert_eq!(j["audioOptions"], serde_json::json!([]));
        assert_eq!(j["errorCode"], "unsupported");
        assert_eq!(j["mode"], "video");
        assert!(empty.into_result().is_err());
    }

    #[test]
    fn merge_keeps_the_first_error_and_takes_metadata() {
        let mut r = Extracted::new("https://e.com/p", Platform::Generic);
        r.fail(ErrorCode::Unsupported, "scan found nothing");
        let mut y = Extracted::new("https://e.com/p", Platform::Generic);
        y.title = "Real title".into();
        y.extractor = "ytdlp".into();
        y.options.push(opt("v", 720, false));
        r.merge_from(y);
        r.finish();
        assert_eq!(r.title, "Real title");
        assert_eq!(r.extractor, "ytdlp");
        assert!(r.error_code.is_none());
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["platform"], "generic");
        assert_eq!(j["platformLabel"], "Link");
        assert_eq!(j["pageUrl"], "https://e.com/p");
    }

    #[test]
    fn invalid_input_is_an_error() {
        let e = Engine::new(None);
        assert!(matches!(
            e.extract("ftp://x/y", &CancelToken::new()),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn generic_page_without_ytdlp_falls_back_to_the_scan() {
        // The scan finds nothing at an unreachable local page: the result
        // is an "unsupported" answer, not an Err.
        let e = Engine::new(None);
        let r = e
            .extract("http://127.0.0.1:9/nothing", &CancelToken::new())
            .unwrap();
        assert_eq!(r.platform, Some(Platform::Generic));
        assert!(r.options.is_empty());
        assert!(r.error_code.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn known_platform_runs_ytdlp() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::testutil::temp_dir("engine-ytdlp");
        let json = d.join("out.json");
        std::fs::write(&json, include_bytes!("../../testdata/youtube.json")).unwrap();
        let p = d.join("yt-dlp");
        std::fs::write(&p, format!("#!/bin/sh\ncat '{}'\n", json.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = Engine::new(Some(YtDlp::new(&p)));
        let r = e
            .extract("https://music.youtube.com/watch?v=abc", &CancelToken::new())
            .unwrap();
        assert_eq!(r.extractor, "ytdlp");
        assert_eq!(r.platform, Some(Platform::YouTube));
        assert_eq!(r.mode, Mode::Audio);
        assert_eq!(r.options[0].height, 2160);
        assert!(r.music.as_ref().is_some_and(|m| m.music_context));

        // A failing yt-dlp gives a classified error.
        std::fs::write(
            &p,
            "#!/bin/sh\necho 'ERROR: [youtube] abc: Private video. Sign in' >&2\nexit 1\n",
        )
        .unwrap();
        let r = e
            .extract("https://youtu.be/abc", &CancelToken::new())
            .unwrap();
        assert_eq!(r.error_code, Some(ErrorCode::LoginRequired));
        assert!(r.error.starts_with("Private video"));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_stops_the_extraction() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::testutil::temp_dir("engine-cancel");
        let p = d.join("yt-dlp");
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut e = Engine::new(Some(YtDlp::new(&p)));
        let c = CancelToken::new();
        let c2 = c.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.cancel(CancelReason::Canceled);
        });
        let t0 = std::time::Instant::now();
        let r = e.extract("https://youtu.be/abc", &c);
        assert_eq!(r.unwrap_err().cancel_reason(), Some(CancelReason::Canceled));
        assert!(t0.elapsed() < Duration::from_secs(3));

        // The engine's own timeout is a failed answer, not an Err.
        e.timeout = Duration::from_millis(200);
        let r = e
            .extract("https://youtu.be/abc", &CancelToken::new())
            .unwrap();
        assert_eq!(r.error_code, Some(ErrorCode::Failed));
        assert!(r.error.contains("too long"));
    }

    #[test]
    fn instagram_answer_from_a_client() {
        let body = include_bytes!("../../testdata/instagram/Ddcpb5hJAte.json");
        let r = parse_instagram(body, "", "https://www.instagram.com/p/Ddcpb5hJAte/").unwrap();
        assert_eq!(r.extractor, "instagram");
        assert_eq!(r.platform, Some(Platform::Instagram));
        assert!(r.has_options());
    }

    #[test]
    fn threads_answer_from_a_client() {
        let body = include_bytes!("../../testdata/instagram/threads_post.html");
        let r = parse_threads(
            body,
            "DTvidE0xAmp",
            "https://www.threads.com/@u/post/DTvidE0xAmp",
        )
        .unwrap();
        assert_eq!(r.extractor, "threads");
        assert_eq!(
            r.page_url,
            "https://www.threads.com/@example_user/post/DTvidE0xAmp"
        );
        assert_eq!(r.options[0].height, 1080);
    }
}
