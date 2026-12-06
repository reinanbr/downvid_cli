//! HTTP plumbing shared by every module: one agent (connection pool),
//! browser-like defaults, retries and small helpers.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ureq::{Agent, ResponseExt};

/// A desktop Chrome UA: some sites serve less (or nothing) to unknown clients.
pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

/// Request headers (yt-dlp's per-format headers, Referer, Cookie...).
pub type Headers = BTreeMap<String, String>;

/// The process-wide agent. TLS is rustls with the ring provider and the
/// Mozilla root store, so the binary has no OpenSSL dependency.
pub fn agent() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        // ring builds everywhere without extra toolchains (cmake, NASM),
        // which keeps the static Linux and Windows builds simple. rustls
        // deprecated it only for lacking post-quantum key exchange.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            // A stalled connection fails instead of hanging forever.
            .timeout_per_read(Some(Duration::from_secs(30)))
            .user_agent(BROWSER_UA)
            .max_redirects(10)
            .build()
            .into()
    })
}

/// An HTTP status that is not 2xx.
#[derive(Debug)]
pub struct HttpStatus {
    pub code: u16,
    pub url: String,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {} from {}", self.code, short_url(&self.url))
    }
}

impl std::error::Error for HttpStatus {}

impl HttpStatus {
    /// Signed CDN links answer these once they expire; retrying is useless.
    pub fn is_expired(&self) -> bool {
        matches!(self.code, 401 | 403 | 404 | 410)
    }
}

/// The host and the start of the path, for messages.
pub fn short_url(u: &str) -> String {
    let s = u.split('?').next().unwrap_or(u);
    if s.len() > 80 {
        format!(
            "{}…",
            &s[..s.char_indices().nth(77).map_or(s.len(), |(i, _)| i)]
        )
    } else {
        s.to_string()
    }
}

/// GET with headers; returns the response whatever its status.
pub fn get(url: &str, headers: &Headers) -> Result<ureq::http::Response<ureq::Body>> {
    let mut req = agent().get(url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req.call()
        .with_context(|| format!("request to {}", short_url(url)))
}

/// GET that fails on non-2xx statuses.
pub fn get_ok(url: &str, headers: &Headers) -> Result<ureq::http::Response<ureq::Body>> {
    let resp = get(url, headers)?;
    let code = resp.status().as_u16();
    if !(200..300).contains(&code) {
        return Err(HttpStatus {
            code,
            url: resp.get_uri().to_string(),
        }
        .into());
    }
    Ok(resp)
}

/// Downloads a small resource (pages, API answers, playlists, covers).
pub fn get_bytes(url: &str, headers: &Headers, limit: u64) -> Result<(Vec<u8>, String)> {
    let mut resp = get_ok(url, headers)?;
    let final_url = resp.get_uri().to_string();
    let body = resp
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .with_context(|| format!("reading {}", short_url(url)))?;
    Ok((body, final_url))
}

/// GET + JSON decode.
pub fn get_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T> {
    let (b, _) = get_bytes(url, &Headers::new(), 4 << 20)?;
    serde_json::from_slice(&b).with_context(|| format!("invalid JSON from {}", short_url(url)))
}

/// POST a JSON body and decode the JSON answer (InnerTube APIs).
pub fn post_json(
    url: &str,
    headers: &Headers,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut req = agent().post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let mut resp = req
        .send(serde_json::to_vec(body)?)
        .with_context(|| format!("request to {}", short_url(url)))?;
    let code = resp.status().as_u16();
    if !(200..300).contains(&code) {
        return Err(HttpStatus {
            code,
            url: url.to_string(),
        }
        .into());
    }
    let b = resp
        .body_mut()
        .with_config()
        .limit(8 << 20)
        .read_to_vec()
        .with_context(|| format!("reading {}", short_url(url)))?;
    serde_json::from_slice(&b).with_context(|| format!("invalid JSON from {}", short_url(url)))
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

/// What a probe request learns about a resource.
#[derive(Debug, Clone)]
pub struct RemoteInfo {
    /// None when unknown.
    pub size: Option<u64>,
    pub content_type: String,
    pub accept_ranges: bool,
    pub final_url: String,
}

/// Asks for the first byte with a Range request: works on servers that
/// reject HEAD and tells whether ranges are supported.
pub fn probe(url: &str, headers: &Headers) -> Result<RemoteInfo> {
    let mut h = headers.clone();
    h.insert("Range".into(), "bytes=0-0".into());
    h.entry("Accept-Encoding".into())
        .or_insert("identity".into());
    let mut resp = get(url, &h)?;
    let code = resp.status().as_u16();
    if !(200..300).contains(&code) {
        return Err(HttpStatus {
            code,
            url: resp.get_uri().to_string(),
        }
        .into());
    }
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    let content_type = header("content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mut info = RemoteInfo {
        size: None,
        content_type,
        accept_ranges: false,
        final_url: resp.get_uri().to_string(),
    };
    if code == 206 {
        info.accept_ranges = true;
        // Content-Range: bytes 0-0/12345
        let cr = header("content-range");
        if let Some((_, total)) = cr.rsplit_once('/') {
            info.size = total.trim().parse().ok();
        }
    } else if let Ok(n) = header("content-length").parse::<u64>() {
        info.size = Some(n);
    }
    // Servers that ignore Range send the whole body; do not read it.
    if code == 206 {
        let _ = resp.body_mut().as_reader().read_to_end(&mut Vec::new());
    }
    Ok(info)
}

/// Runs `f` up to `attempts` times with exponential backoff (1, 2, 4… s).
/// Expired links and 4xx answers other than 408/429 are not retried.
pub fn retry<T>(attempts: u32, what: &str, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = anyhow!("{what}: no attempt made");
    for i in 0..attempts {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                if let Some(s) = e.downcast_ref::<HttpStatus>()
                    && (400..500).contains(&s.code)
                    && s.code != 408
                    && s.code != 429
                {
                    return Err(e);
                }
                last = e;
                if i + 1 < attempts {
                    std::thread::sleep(Duration::from_secs(1 << i.min(4)));
                }
            }
        }
    }
    Err(last.context(format!("{what}: giving up after {attempts} attempts")))
}

/// Fails with a readable message when the body is an HTML error page
/// instead of the expected media.
pub fn ensure_not_html(body: &[u8], url: &str) -> Result<()> {
    let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_lowercase();
    if head.trim_start().starts_with("<!doctype html") || head.trim_start().starts_with("<html") {
        bail!("{} returned a web page instead of media", short_url(url));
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
        assert!(short_url(&long).chars().count() <= 78);
    }

    #[test]
    fn expired_statuses() {
        for c in [401, 403, 404, 410] {
            assert!(
                HttpStatus {
                    code: c,
                    url: String::new()
                }
                .is_expired()
            );
        }
        assert!(
            !HttpStatus {
                code: 500,
                url: String::new()
            }
            .is_expired()
        );
    }

    #[test]
    fn retry_stops_on_client_errors() {
        let mut n = 0;
        let r: Result<()> = retry(5, "x", || {
            n += 1;
            Err(HttpStatus {
                code: 403,
                url: String::new(),
            }
            .into())
        });
        assert!(r.is_err());
        assert_eq!(n, 1);
    }
}
