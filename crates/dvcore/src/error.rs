//! The error type of every dvcore operation.
//!
//! Errors are typed so that consumers can answer the same way the Go
//! backends did: an HTTP status from a media server ([`Error::Http`]), a
//! transient network problem ([`Error::Network`], retried by the job
//! manager), a cancellation ([`Error::Canceled`]), or an extraction failure
//! with a stable [`ErrorCode`] for the API (`login_required`, `not_found`...).

use std::fmt;

use serde::{Deserialize, Serialize};

/// `Result` with [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Stable error codes of an extraction without options (the web API's
/// `errorCode` values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Only signed-in users see it (private, age-restricted, stories).
    LoginRequired,
    /// The post has no media (a text-only Threads post).
    NoMedia,
    /// Removed, private or expired.
    NotFound,
    /// No extractor and nothing found in the page.
    Unsupported,
    /// The music-service track was not found on YouTube Music.
    #[serde(rename = "music_no_match")]
    MusicNoMatch,
    /// Anything else.
    #[serde(rename = "extract_failed")]
    Failed,
}

impl ErrorCode {
    /// The API value (`"login_required"`, `"extract_failed"`...).
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::LoginRequired => "login_required",
            ErrorCode::NoMedia => "no_media",
            ErrorCode::NotFound => "not_found",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::MusicNoMatch => "music_no_match",
            ErrorCode::Failed => "extract_failed",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a [`CancelToken`](crate::CancelToken) stopped an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CancelReason {
    /// The user canceled: partial data may be removed.
    Canceled,
    /// The user paused: partial data is kept for a later resume.
    Paused,
    /// A deadline (`Limits::max_job_duration`, an extraction timeout) passed.
    Timeout,
    /// The consumer is shutting down.
    Shutdown,
}

impl fmt::Display for CancelReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CancelReason::Canceled => "canceled",
            CancelReason::Paused => "paused",
            CancelReason::Timeout => "timed out",
            CancelReason::Shutdown => "shutting down",
        })
    }
}

/// A non-2xx HTTP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    /// The status code.
    pub status: u16,
    /// The URL that answered (shortened in messages).
    pub url: String,
}

impl HttpError {
    /// Signed CDN links answer these once they expire: retrying is useless,
    /// a new extraction is needed.
    pub fn is_expired(&self) -> bool {
        matches!(self.status, 401 | 403 | 404 | 410)
    }

    /// Statuses worth retrying later (server trouble, rate limits).
    pub fn is_transient(&self) -> bool {
        self.status == 408 || self.status == 429 || self.status >= 500
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            401 | 403 => write!(
                f,
                "access denied (HTTP {}): the server requires login/token or blocks external downloads",
                self.status
            ),
            404 | 410 => write!(
                f,
                "not found (HTTP {}): the link may have expired",
                self.status
            ),
            429 => f.write_str("too many requests (HTTP 429): try again in a few minutes"),
            s => write!(f, "HTTP {s} at {}", crate::net::short_url(&self.url)),
        }
    }
}

impl std::error::Error for HttpError {}

/// Every failure dvcore reports.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A server answered with a non-2xx status.
    #[error("{0}")]
    Http(HttpError),
    /// A transport problem: DNS, refused or reset connection, TLS, a
    /// stalled read. Worth retrying later.
    #[error("{0}")]
    Network(String),
    /// Stopped by a [`CancelToken`](crate::CancelToken).
    #[error("{0}")]
    Canceled(CancelReason),
    /// A local file operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Extraction found nothing downloadable; `code` is the API error code
    /// and `unsupported` tells the caller to try the generic page scan.
    #[error("{message}")]
    Extract {
        /// The stable API code.
        code: ErrorCode,
        /// A short message for people.
        message: String,
        /// The extractor does not handle the link (try the page scan).
        unsupported: bool,
    },
    /// The address is not on the public internet and
    /// [`net::NetConfig::block_private`](crate::net::NetConfig) is on.
    #[error("refused: the address is not on the public internet")]
    PrivateAddress,
    /// The input is not acceptable (bad URL, missing field).
    #[error("{0}")]
    Invalid(String),
    /// A file is larger than `Limits::max_file_size`.
    #[error("the file is larger than the {limit} bytes allowed")]
    TooLarge {
        /// The limit in bytes.
        limit: u64,
    },
    /// Media processing failed (ffmpeg or the built-in remuxer).
    #[error("{0}")]
    Media(String),
    /// Anything else, with a message.
    #[error("{0}")]
    Other(String),
    /// Another error with what was being done.
    #[error("{context}: {source}")]
    Context {
        /// What was being done.
        context: String,
        /// The cause.
        #[source]
        source: Box<Error>,
    },
}

impl Error {
    /// An [`Error::Other`] with a message.
    pub fn msg(m: impl Into<String>) -> Self {
        Error::Other(m.into())
    }

    /// An extraction failure with its API code.
    pub fn extract(code: ErrorCode, message: impl Into<String>) -> Self {
        Error::Extract {
            code,
            message: message.into(),
            unsupported: false,
        }
    }

    /// The innermost error (through [`Error::Context`]).
    pub fn root(&self) -> &Error {
        match self {
            Error::Context { source, .. } => source.root(),
            e => e,
        }
    }

    /// The HTTP status, when the root cause is one.
    pub fn http_status(&self) -> Option<u16> {
        match self.root() {
            Error::Http(h) => Some(h.status),
            _ => None,
        }
    }

    /// The cancellation reason, when the root cause is one.
    pub fn cancel_reason(&self) -> Option<CancelReason> {
        match self.root() {
            Error::Canceled(r) => Some(*r),
            _ => None,
        }
    }

    /// True for cancellations (any reason).
    pub fn is_canceled(&self) -> bool {
        self.cancel_reason().is_some()
    }

    /// The source URL refuses the request (signed links expire): a new
    /// extraction is needed.
    pub fn is_expired(&self) -> bool {
        matches!(self.root(), Error::Http(h) if h.is_expired())
    }

    /// Connectivity problems worth retrying later (the job manager's
    /// "waiting" state).
    pub fn is_network(&self) -> bool {
        match self.root() {
            Error::Http(h) => h.is_transient(),
            Error::Network(_) => true,
            Error::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::BrokenPipe
            ),
            _ => false,
        }
    }

    /// Worth retrying at once (a transient HTTP status or transport error),
    /// the policy of ranged downloads and HLS segments.
    pub fn is_retryable(&self) -> bool {
        match self.root() {
            Error::Http(h) => h.is_transient(),
            Error::Network(_) => true,
            Error::Io(e) => e.kind() != std::io::ErrorKind::StorageFull,
            _ => false,
        }
    }

    /// The API error code: the extraction's own, else `extract_failed`.
    pub fn code(&self) -> ErrorCode {
        match self.root() {
            Error::Extract { code, .. } => *code,
            Error::Http(h) if h.status == 404 || h.status == 410 => ErrorCode::NotFound,
            _ => ErrorCode::Failed,
        }
    }

    /// Wraps the error with what was being done.
    pub fn context(self, c: impl Into<String>) -> Self {
        Error::Context {
            context: c.into(),
            source: Box::new(self),
        }
    }
}

impl From<HttpError> for Error {
    fn from(e: HttpError) -> Self {
        Error::Http(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Other(format!("invalid JSON: {e}"))
    }
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        match e {
            ureq::Error::StatusCode(s) => Error::Http(HttpError {
                status: s,
                url: String::new(),
            }),
            ureq::Error::Io(io) => match io.kind() {
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                    Error::Network("read timeout: the server stopped sending data".into())
                }
                _ => Error::Network(io.to_string()),
            },
            ureq::Error::Timeout(t) => Error::Network(format!("timeout ({t})")),
            ureq::Error::HostNotFound => Error::Network("no such host".into()),
            ureq::Error::ConnectionFailed => Error::Network("connection refused".into()),
            ureq::Error::BodyExceedsLimit(n) => {
                Error::Other(format!("the answer is larger than {n} bytes"))
            }
            ureq::Error::Other(o) if o.is::<PrivateAddressError>() => Error::PrivateAddress,
            e @ (ureq::Error::Tls(_) | ureq::Error::Protocol(_) | ureq::Error::Rustls(_)) => {
                Error::Network(format!("tls handshake/protocol: {e}"))
            }
            e => Error::Network(e.to_string()),
        }
    }
}

/// Marker error the address guard hands to ureq.
#[derive(Debug)]
pub(crate) struct PrivateAddressError;

impl fmt::Display for PrivateAddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("refused: the address is not on the public internet")
    }
}

impl std::error::Error for PrivateAddressError {}

/// Adds [`context`](ResultExt::context) to results, like `anyhow`.
pub trait ResultExt<T> {
    /// Wraps the error with what was being done.
    fn context(self, c: impl Into<String>) -> Result<T>;
    /// Wraps the error with a lazily built description.
    fn with_context<S: Into<String>>(self, f: impl FnOnce() -> S) -> Result<T>;
}

impl<T, E: Into<Error>> ResultExt<T> for std::result::Result<T, E> {
    fn context(self, c: impl Into<String>) -> Result<T> {
        self.map_err(|e| e.into().context(c))
    }

    fn with_context<S: Into<String>>(self, f: impl FnOnce() -> S) -> Result<T> {
        self.map_err(|e| e.into().context(f()))
    }
}

impl<T> ResultExt<T> for Option<T> {
    fn context(self, c: impl Into<String>) -> Result<T> {
        self.ok_or_else(|| Error::Other(c.into()))
    }

    fn with_context<S: Into<String>>(self, f: impl FnOnce() -> S) -> Result<T> {
        self.ok_or_else(|| Error::Other(f().into()))
    }
}

/// `return Err(Error::Other(format!(...)))`.
macro_rules! bail {
    ($($t:tt)*) => {
        return Err($crate::Error::Other(format!($($t)*)))
    };
}

/// `Error::Other(format!(...))`.
macro_rules! err {
    ($($t:tt)*) => {
        $crate::Error::Other(format!($($t)*))
    };
}

pub(crate) use {bail, err};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_goes_through_context() {
        let e = Error::Http(HttpError {
            status: 403,
            url: "https://cdn/x".into(),
        })
        .context("video");
        assert!(e.is_expired());
        assert!(!e.is_network());
        assert_eq!(e.http_status(), Some(403));
        let n = Error::Http(HttpError {
            status: 503,
            url: String::new(),
        })
        .context("a");
        assert!(n.is_network() && n.is_retryable());
        assert!(Error::Canceled(CancelReason::Paused).is_canceled());
        assert_eq!(
            Error::extract(ErrorCode::LoginRequired, "x").code(),
            ErrorCode::LoginRequired
        );
        assert_eq!(
            serde_json::to_string(&ErrorCode::MusicNoMatch).unwrap(),
            "\"music_no_match\""
        );
        assert_eq!(
            serde_json::to_string(&ErrorCode::Failed).unwrap(),
            "\"extract_failed\""
        );
    }
}
