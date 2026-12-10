//! HTTP: one shared agent (connection pool), browser-like request headers,
//! typed errors, retries, the address guard for public servers, and the
//! parallel ranged downloader ([`ranged`]).
//!
//! Every call is blocking (ureq over rustls with the *ring* provider and the
//! Mozilla roots: no OpenSSL, builds for Android as is). Media requests go
//! over HTTP/1.1, so each parallel range gets its own TCP connection.

mod guard;
pub mod ranged;

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use ureq::{Agent, ResponseExt};

use crate::cancel::CancelToken;
use crate::error::{Error, HttpError, Result, ResultExt};

pub(crate) use guard::block_private;
pub use guard::{is_public_addr, set_block_private};
pub use ranged::{DownloadOptions, download_file};

/// A desktop Chrome UA: some sites serve less (or nothing) to unknown clients.
pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

/// Process-wide HTTP settings (see [`configure`]).
#[derive(Debug, Clone, PartialEq)]
pub struct NetConfig {
    /// User-Agent when a request does not bring its own.
    pub user_agent: String,
    /// `Accept-Language` sent with every request (`None`: not sent).
    pub accept_language: Option<String>,
    /// Refuse connections to non-public addresses (loopback, private,
    /// link-local, CGNAT, multicast), checked on the resolved addresses.
    /// A public server must turn it on: the URLs come from its users.
    pub block_private: bool,
    /// Connection timeout.
    pub connect_timeout: Duration,
    /// Time to wait for the response headers.
    pub response_timeout: Duration,
    /// A read that delivers nothing for this long fails (stalled server).
    pub read_timeout: Duration,
}

impl Default for NetConfig {
    fn default() -> Self {
        NetConfig {
            user_agent: BROWSER_UA.into(),
            accept_language: None,
            block_private: false,
            connect_timeout: Duration::from_secs(20),
            response_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(30),
        }
    }
}

static CONFIG: RwLock<Option<NetConfig>> = RwLock::new(None);
static AGENTS: Mutex<Vec<(Duration, Agent)>> = Mutex::new(Vec::new());

/// Sets the process-wide HTTP settings. Call it once at start-up (later
/// calls apply to new requests; pooled connections are dropped).
pub fn configure(cfg: NetConfig) {
    set_block_private(cfg.block_private);
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = Some(cfg);
    AGENTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// The current settings.
pub fn config() -> NetConfig {
    CONFIG
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// An agent whose reads time out after `read_timeout` (agents are cached
/// per timeout and share nothing but the settings).
pub(crate) fn agent_with(read_timeout: Duration) -> Agent {
    let mut agents = AGENTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, a)) = agents.iter().find(|(d, _)| *d == read_timeout) {
        return a.clone();
    }
    // ring builds everywhere without extra toolchains (cmake, NASM), which
    // keeps the static Linux, Windows and Android builds simple.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = config();
    let conf = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(cfg.connect_timeout))
        .timeout_recv_response(Some(cfg.response_timeout))
        // A stalled connection fails instead of hanging forever.
        .timeout_per_read(Some(read_timeout))
        .user_agent(cfg.user_agent.as_str())
        .max_redirects(10)
        .max_idle_connections_per_host(2 * crate::config::MAX_CONNECTIONS)
        .build();
    let a = Agent::with_parts(
        conf,
        ureq::unversioned::transport::DefaultConnector::default(),
        guard::GuardResolver::default(),
    );
    agents.push((read_timeout, a.clone()));
    a
}

/// The default agent.
pub(crate) fn agent() -> Agent {
    agent_with(config().read_timeout)
}

/// Request headers of a probe or download. Referer and Cookie matter: many
/// CDNs reject media requests without the page's Referer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Headers {
    /// User-Agent (the WebView's on Android); empty = [`NetConfig::user_agent`].
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::model::de_null_string"
    )]
    pub user_agent: String,
    /// The page the media is on.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::model::de_null_string"
    )]
    pub referer: String,
    /// Cookie header.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::model::de_null_string"
    )]
    pub cookie: String,
    /// Extra headers required by the source (yt-dlp's `http_headers`);
    /// they override the defaults above.
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "de_null_map"
    )]
    pub extra: BTreeMap<String, String>,
}

fn de_null_map<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error> {
    Ok(Option::<BTreeMap<String, String>>::deserialize(d)?.unwrap_or_default())
}

impl Headers {
    /// No headers but the defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Extra headers from a map (yt-dlp's `http_headers`).
    pub fn from_map(m: &BTreeMap<String, String>) -> Self {
        Headers {
            extra: m.clone(),
            ..Default::default()
        }
    }

    /// With a Referer.
    pub fn with_referer(mut self, r: impl Into<String>) -> Self {
        self.referer = r.into();
        self
    }

    /// Adds an extra header (replacing one of the same name).
    pub fn set(&mut self, k: &str, v: impl Into<String>) {
        self.extra.retain(|x, _| !x.eq_ignore_ascii_case(k));
        self.extra.insert(k.to_string(), v.into());
    }

    /// The final header list for a request to `target`: defaults, then
    /// Referer/Origin/Cookie, then the extra headers (case-insensitive
    /// override; each name sent once).
    pub fn resolve(&self, target: &str) -> Vec<(String, String)> {
        let cfg = config();
        let mut out: Vec<(String, String)> = Vec::with_capacity(8);
        let mut set = |k: &str, v: String| {
            out.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
            out.push((k.to_string(), v));
        };
        set(
            "User-Agent",
            if self.user_agent.is_empty() {
                cfg.user_agent.clone()
            } else {
                self.user_agent.clone()
            },
        );
        set("Accept", "*/*".into());
        if let Some(l) = &cfg.accept_language {
            set("Accept-Language", l.clone());
        }
        if !self.referer.is_empty() {
            let (r, o) = browser_referer(&self.referer, target);
            set("Referer", r);
            if !o.is_empty() {
                set("Origin", o);
            }
        }
        if !self.cookie.is_empty() {
            set("Cookie", self.cookie.clone());
        }
        for (k, v) in &self.extra {
            set(k, v.clone());
        }
        out
    }
}

/// The Referer and Origin a browser sends from page `referer` to `target`.
/// Cross-origin it sends only the page's origin as Referer (Chrome's default
/// strict-origin-when-cross-origin policy): some CDNs answer 410 to a full
/// page URL next to an Origin header, a combination no browser produces.
pub fn browser_referer(referer: &str, target: &str) -> (String, String) {
    let o = origin(referer);
    if o.is_empty() || o == origin(target) {
        return (referer.to_string(), o);
    }
    (format!("{o}/"), o)
}

fn origin(u: &str) -> String {
    let Some(i) = u.find("://") else {
        return String::new();
    };
    match u[i + 3..].find(['/', '?', '#']) {
        Some(j) => u[..i + 3 + j].to_string(),
        None => u.to_string(),
    }
}

/// The host and the start of the path, for messages.
pub fn short_url(u: &str) -> String {
    let s = u.split('?').next().unwrap_or(u);
    if s.chars().count() > 80 {
        let cut = s.char_indices().nth(77).map_or(s.len(), |(i, _)| i);
        format!("{}...", &s[..cut])
    } else {
        s.to_string()
    }
}

/// A response with a 2xx status.
pub type Response = ureq::http::Response<ureq::Body>;

/// Sends a request with `h` plus `extra` headers on `agent`; non-2xx
/// answers become [`Error::Http`].
pub(crate) fn send(
    agent: &Agent,
    method: &str,
    url: &str,
    h: &Headers,
    extra: &[(&str, &str)],
    body: Option<(&str, &[u8])>,
) -> Result<Response> {
    let mut hs = h.resolve(url);
    for (k, v) in extra {
        hs.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
        hs.push((k.to_string(), v.to_string()));
    }
    let resp = match (method, body) {
        ("POST", Some((ctype, b))) => {
            let mut req = agent.post(url).header("Content-Type", ctype);
            for (k, v) in &hs {
                req = req.header(k.as_str(), v.as_str());
            }
            req.send(b)
        }
        ("HEAD", _) => {
            let mut req = agent.head(url);
            for (k, v) in &hs {
                req = req.header(k.as_str(), v.as_str());
            }
            req.call()
        }
        _ => {
            let mut req = agent.get(url);
            for (k, v) in &hs {
                req = req.header(k.as_str(), v.as_str());
            }
            req.call()
        }
    };
    let resp =
        resp.map_err(|e| Error::from(e).context(format!("request to {}", short_url(url))))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Error::Http(HttpError {
            status,
            url: resp.get_uri().to_string(),
        }));
    }
    Ok(resp)
}

/// GET that fails on non-2xx statuses.
pub fn get(url: &str, h: &Headers) -> Result<Response> {
    send(&agent(), "GET", url, h, &[], None)
}

/// Reads a whole body, refusing more than `limit` bytes.
pub(crate) fn read_body(resp: &mut Response, limit: u64, url: &str) -> Result<Vec<u8>> {
    resp.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .with_context(|| format!("reading {}", short_url(url)))
}

/// Downloads a small resource (pages, API answers, playlists, covers):
/// the body (at most `limit` bytes) and the final URL after redirects.
pub fn get_bytes(url: &str, h: &Headers, limit: u64) -> Result<(Vec<u8>, String)> {
    let mut resp = get(url, h)?;
    let final_url = resp.get_uri().to_string();
    Ok((read_body(&mut resp, limit, url)?, final_url))
}

/// [`get_bytes`] plus the response's `Content-Type` (lowercase, no
/// parameters).
pub fn get_page(url: &str, h: &Headers, limit: u64) -> Result<(Vec<u8>, String, String)> {
    let mut resp = get(url, h)?;
    let final_url = resp.get_uri().to_string();
    let ctype = content_type(&resp);
    Ok((read_body(&mut resp, limit, url)?, final_url, ctype))
}

/// GET + JSON decode (4 MiB at most).
pub fn get_json<T: serde::de::DeserializeOwned>(url: &str, h: &Headers) -> Result<T> {
    let (b, _) = get_bytes(url, h, 4 << 20)?;
    serde_json::from_slice(&b)
        .map_err(|e| Error::Other(format!("invalid JSON from {}: {e}", short_url(url))))
}

/// POSTs `body` with `content_type`; returns the answer (at most `limit`
/// bytes) and the final URL.
pub fn post(
    url: &str,
    h: &Headers,
    content_type: &str,
    body: &[u8],
    limit: u64,
) -> Result<(Vec<u8>, String)> {
    let mut resp = send(&agent(), "POST", url, h, &[], Some((content_type, body)))?;
    let final_url = resp.get_uri().to_string();
    Ok((read_body(&mut resp, limit, url)?, final_url))
}

/// POSTs a JSON body and decodes the JSON answer (InnerTube APIs).
pub fn post_json(url: &str, h: &Headers, body: &serde_json::Value) -> Result<serde_json::Value> {
    let (b, _) = post(
        url,
        h,
        "application/json",
        &serde_json::to_vec(body)?,
        8 << 20,
    )?;
    serde_json::from_slice(&b)
        .map_err(|e| Error::Other(format!("invalid JSON from {}: {e}", short_url(url))))
}

/// Follows redirects and returns the final URL (short links).
pub fn resolve_redirects(url: &str) -> Result<String> {
    let mut resp = get(url, &Headers::new())?;
    let final_url = resp.get_uri().to_string();
    // Drain a little so the connection can be reused; errors do not matter.
    let _ = resp
        .body_mut()
        .as_reader()
        .take(64 << 10)
        .read_to_end(&mut Vec::new());
    Ok(final_url)
}

fn header(resp: &Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn content_type(resp: &Response) -> String {
    header(resp, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// What a probe request learns about a resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInfo {
    /// `None` when unknown.
    pub size: Option<u64>,
    /// Lowercase, without parameters.
    pub content_type: String,
    /// The server answered the Range request with 206.
    pub accept_ranges: bool,
    /// The URL after redirects.
    pub final_url: String,
}

/// Asks for the first byte with a Range request: works on servers that
/// reject HEAD and tells whether ranges are supported.
pub fn probe(url: &str, h: &Headers) -> Result<RemoteInfo> {
    probe_with(&agent(), url, h)
}

pub(crate) fn probe_with(agent: &Agent, url: &str, h: &Headers) -> Result<RemoteInfo> {
    let mut resp = send(
        agent,
        "GET",
        url,
        h,
        &[("Range", "bytes=0-0"), ("Accept-Encoding", "identity")],
        None,
    )?;
    let code = resp.status().as_u16();
    let mut info = RemoteInfo {
        size: None,
        content_type: content_type(&resp),
        accept_ranges: false,
        final_url: resp.get_uri().to_string(),
    };
    if code == 206 {
        info.accept_ranges = true;
        // Content-Range: bytes 0-0/12345
        let cr = header(&resp, "content-range");
        if let Some((_, total)) = cr.rsplit_once('/') {
            info.size = total.trim().parse().ok();
        }
        let _ = resp
            .body_mut()
            .as_reader()
            .take(1024)
            .read_to_end(&mut Vec::new());
    } else if let Ok(n) = header(&resp, "content-length").parse::<u64>() {
        // Servers that ignore Range send the whole body: it is not read.
        info.size = Some(n);
    }
    Ok(info)
}

/// Runs `f` up to `attempts` times with backoff (0.5 s x attempt^2).
/// Answers that a retry cannot change (4xx other than 408/429, invalid
/// input, cancellation) are returned at once.
pub fn retry<T>(attempts: u32, what: &str, f: impl FnMut() -> Result<T>) -> Result<T> {
    retry_until(attempts, what, &CancelToken::none(), f)
}

/// [`retry`] that stops waiting and returns at once when `cancel` fires.
pub fn retry_until<T>(
    attempts: u32,
    what: &str,
    cancel: &CancelToken,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut last = Error::Other(format!("{what}: no attempt made"));
    for i in 0..attempts.max(1) {
        cancel.check()?;
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                if !e.is_retryable() {
                    return Err(e);
                }
                last = e;
                if i + 1 < attempts {
                    cancel.sleep(backoff(i + 1))?;
                }
            }
        }
    }
    Err(last.context(format!("{what}: giving up after {attempts} attempts")))
}

/// The pause before attempt `n` (1-based): 0.5 s x n^2.
pub(crate) fn backoff(n: u32) -> Duration {
    Duration::from_millis(500 * u64::from(n * n))
}

/// Fails with a readable message when the body is an HTML error page
/// instead of the expected media.
pub fn ensure_not_html(body: &[u8], url: &str) -> Result<()> {
    let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_lowercase();
    let t = head.trim_start();
    if t.starts_with("<!doctype html") || t.starts_with("<html") {
        return Err(Error::Other(format!(
            "{} returned a web page instead of media",
            short_url(url)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_url_drops_query_and_cuts() {
        assert_eq!(short_url("https://a.b/c?x=1"), "https://a.b/c");
        let long = format!("https://example.com/{}", "a".repeat(200));
        assert!(short_url(&long).chars().count() <= 80);
    }

    #[test]
    fn retry_stops_on_client_errors() {
        let mut n = 0;
        let r: Result<()> = retry(5, "x", || {
            n += 1;
            Err(Error::Http(HttpError {
                status: 403,
                url: String::new(),
            }))
        });
        assert!(r.is_err());
        assert_eq!(n, 1);
    }

    #[test]
    fn browser_referer_cross_origin() {
        let page = "https://www.site.com/view?id=1#t=3";
        assert_eq!(
            browser_referer(page, "https://cdn.site-media.com/v/master.m3u8"),
            (
                "https://www.site.com/".into(),
                "https://www.site.com".into()
            )
        );
        assert_eq!(
            browser_referer(page, "https://www.site.com/api/x"),
            (page.into(), "https://www.site.com".into())
        );
    }

    #[test]
    fn headers_override_case_insensitively() {
        let mut h = Headers::new().with_referer("https://a.com/p");
        h.cookie = "a=1".into();
        h.set("user-agent", "UA2");
        h.set("Referer", "https://b.com/");
        let r = h.resolve("https://a.com/x");
        let get = |k: &str| {
            r.iter()
                .filter(|(x, _)| x.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(get("User-Agent"), ["UA2"]);
        assert_eq!(get("Referer"), ["https://b.com/"]);
        assert_eq!(get("Cookie"), ["a=1"]);
        assert_eq!(get("Origin"), ["https://a.com"]);
    }

    #[test]
    fn headers_json_like_go() {
        let h: Headers =
            serde_json::from_str(r#"{"userAgent":null,"referer":"r","extra":null}"#).unwrap();
        assert_eq!(h.referer, "r");
        assert_eq!(serde_json::to_string(&h).unwrap(), r#"{"referer":"r"}"#);
    }
}
