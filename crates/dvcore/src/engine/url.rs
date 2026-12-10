//! Input checks and platform detection of a link.

use std::net::{IpAddr, ToSocketAddrs};

use url::{Host, Url};

use crate::error::{Error, Result};
use crate::link::{self, Platform};
use crate::net;

/// The message of every refused URL.
pub const BAD_URL: &str = "not a public http(s) URL";

/// Validates user input (the Go `ParseURL`): http(s), a host, no
/// credentials, and, when [`NetConfig::block_private`](crate::net::NetConfig)
/// is on, a host that resolves to public addresses only.
///
/// Fails with [`Error::Invalid`].
pub fn parse_url(raw: &str) -> Result<Url> {
    parse_url_with(raw, net::block_private())
}

fn parse_url_with(raw: &str, block_private: bool) -> Result<Url> {
    let bad = || Error::Invalid(BAD_URL.into());
    let u = Url::parse(raw.trim()).map_err(|_| bad())?;
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some()
    {
        return Err(bad());
    }
    let host = u.host().ok_or_else(bad)?;
    if !block_private {
        return Ok(u);
    }
    let ip = match host {
        Host::Ipv4(a) => Some(IpAddr::V4(a)),
        Host::Ipv6(a) => Some(IpAddr::V6(a)),
        Host::Domain(_) => None,
    };
    if let Some(ip) = ip {
        return if net::is_public_addr(ip) {
            Ok(u)
        } else {
            Err(bad())
        };
    }
    let name = u.host_str().unwrap_or_default().to_lowercase();
    if name == "localhost" || name.ends_with(".localhost") {
        return Err(bad());
    }
    let addrs: Vec<IpAddr> = (name.as_str(), 443)
        .to_socket_addrs()
        .map(|a| a.map(|s| s.ip()).collect())
        .unwrap_or_default();
    if addrs.is_empty() {
        return Err(Error::Invalid(format!(
            "{BAD_URL}: {name} does not resolve"
        )));
    }
    if addrs.iter().all(|a| net::is_public_addr(*a)) {
        Ok(u)
    } else {
        Err(bad())
    }
}

/// The platform of a URL (by host; lookalike domains do not match).
pub fn detect_platform(u: &Url) -> Platform {
    link::detect(u.host_str().unwrap_or_default())
}

/// Links about the song rather than the video open in "audio only":
/// music services, SoundCloud and music.youtube.com.
pub fn prefers_audio(u: &Url, p: Platform) -> bool {
    p.is_music_service()
        || p == Platform::SoundCloud
        || u.host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("music.youtube.com"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Go: TestDetectPlatform.
    #[test]
    fn platforms() {
        for (raw, want) in [
            ("https://www.youtube.com/watch?v=1", Platform::YouTube),
            ("https://youtu.be/abc", Platform::YouTube),
            ("https://www.instagram.com/reel/abc/", Platform::Instagram),
            (
                "https://www.threads.com/@u/post/DTvidE0xAmp",
                Platform::Threads,
            ),
            (
                "https://www.threads.net/share/_6Jr3daHS/",
                Platform::Threads,
            ),
            ("https://vm.tiktok.com/ZMabc/", Platform::TikTok),
            ("https://twitter.com/u/status/1", Platform::X),
            ("https://fb.watch/abc/", Platform::Facebook),
            (
                "https://open.spotify.com/track/4cOdK2wGLETKBW3",
                Platform::Spotify,
            ),
            ("https://www.deezer.com/br/track/14408104", Platform::Deezer),
            (
                "https://music.apple.com/br/album/x/1?i=2",
                Platform::AppleMusic,
            ),
            ("https://soundcloud.com/artist/track", Platform::SoundCloud),
            ("https://notyoutube.com/watch", Platform::Generic),
            ("https://example.com/video.mp4", Platform::Generic),
        ] {
            assert_eq!(detect_platform(&Url::parse(raw).unwrap()), want, "{raw}");
        }
        let u = Url::parse("https://music.youtube.com/watch?v=x").unwrap();
        assert!(prefers_audio(&u, detect_platform(&u)));
        assert_eq!(
            serde_json::to_string(&Platform::AppleMusic).unwrap(),
            "\"applemusic\""
        );
    }

    // Go: TestParseURL.
    #[test]
    fn url_guard() {
        for bad in [
            "",
            "ftp://x.com/a",
            "javascript:alert(1)",
            "http://user:pass@example.com/",
        ] {
            assert!(parse_url_with(bad, false).is_err(), "{bad}");
        }
        assert!(
            parse_url_with("http://127.0.0.1:8080/", false).is_ok(),
            "guard off"
        );
        for bad in [
            "http://127.0.0.1:8080/",
            "http://localhost/",
            "http://10.0.0.5/x",
            "http://[::1]/",
            "http://169.254.169.254/latest",
            "http://a.localhost/",
        ] {
            assert!(parse_url_with(bad, true).is_err(), "{bad}");
        }
        assert!(parse_url_with(" https://1.1.1.1/x ", true).is_ok());
    }
}
