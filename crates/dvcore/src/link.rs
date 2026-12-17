//! Link classification (port of the app's `LinkParser`): finds the URL in
//! arbitrary text and tells which platform it belongs to.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Platforms with dedicated handling (routes, error messages, defaults).
/// Serializes as the web API's values (`"youtube"`, `"applemusic"`...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    /// youtube.com, youtu.be, music.youtube.com.
    YouTube,
    /// instagram.com.
    Instagram,
    /// threads.net, threads.com.
    Threads,
    /// tiktok.com.
    TikTok,
    /// kwai.com.
    Kwai,
    /// x.com, twitter.com.
    X,
    /// facebook.com, fb.watch.
    Facebook,
    /// soundcloud.com.
    SoundCloud,
    /// spotify.com (metadata only).
    Spotify,
    /// deezer.com (metadata only).
    Deezer,
    /// music.apple.com (metadata only).
    AppleMusic,
    /// Any other site.
    Generic,
}

impl Platform {
    /// Every platform with dedicated handling (the web API's `/v1/info`).
    pub const ALL: [Platform; 11] = [
        Platform::YouTube,
        Platform::Instagram,
        Platform::Threads,
        Platform::TikTok,
        Platform::Kwai,
        Platform::X,
        Platform::Facebook,
        Platform::SoundCloud,
        Platform::Spotify,
        Platform::Deezer,
        Platform::AppleMusic,
    ];

    /// The display name used in messages.
    pub fn label(self) -> &'static str {
        match self {
            Platform::YouTube => "YouTube",
            Platform::Instagram => "Instagram",
            Platform::Threads => "Threads",
            Platform::TikTok => "TikTok",
            Platform::Kwai => "Kwai",
            Platform::X => "X / Twitter",
            Platform::Facebook => "Facebook",
            Platform::SoundCloud => "SoundCloud",
            Platform::Spotify => "Spotify",
            Platform::Deezer => "Deezer",
            Platform::AppleMusic => "Apple Music",
            Platform::Generic => "Link",
        }
    }

    /// The API value (`"youtube"`, `"generic"`...).
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::YouTube => "youtube",
            Platform::Instagram => "instagram",
            Platform::Threads => "threads",
            Platform::TikTok => "tiktok",
            Platform::Kwai => "kwai",
            Platform::X => "x",
            Platform::Facebook => "facebook",
            Platform::SoundCloud => "soundcloud",
            Platform::Spotify => "spotify",
            Platform::Deezer => "deezer",
            Platform::AppleMusic => "applemusic",
            Platform::Generic => "generic",
        }
    }

    /// Spotify/Deezer/Apple Music: their audio is DRM-protected, so only the
    /// metadata is read and the same recording is found on YouTube Music.
    pub fn is_music_service(self) -> bool {
        matches!(
            self,
            Platform::Spotify | Platform::Deezer | Platform::AppleMusic
        )
    }
}

/// A link found in shared text.
#[derive(Debug, Clone)]
pub struct SharedLink {
    /// The URL.
    pub url: String,
    /// Its host, lowercase.
    pub host: String,
    /// Its platform.
    pub platform: Platform,
}

impl SharedLink {
    /// Spotify/Deezer/Apple Music: their audio is DRM-protected, so only the
    /// metadata is read and the same recording is found on YouTube Music.
    pub fn is_music_service(&self) -> bool {
        self.platform.is_music_service()
    }

    /// Links about the song rather than the video default to audio only.
    pub fn prefers_audio(&self) -> bool {
        self.is_music_service()
            || self.platform == Platform::SoundCloud
            || self.host == "music.youtube.com"
    }

    /// A link to a whole playlist (youtube.com/playlist?list=…, also on
    /// YouTube Music), not to one video of it: downloading it means every
    /// entry. A watch?v=…&list=… link is still the one video.
    pub fn is_playlist_page(&self) -> bool {
        static PLAYLIST: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^https?://[^/]+/(?:playlist|browse/VL[\w-]+)(?:[/?#]|$)").unwrap()
        });
        self.platform == Platform::YouTube
            && PLAYLIST.is_match(&self.url)
            && (self.url.contains("list=") || self.url.contains("/browse/VL"))
    }

    /// What the output shows as the source.
    pub fn source_label(&self) -> String {
        if self.host == "music.youtube.com" {
            "YouTube Music".into()
        } else if self.platform != Platform::Generic {
            self.platform.label().into()
        } else {
            self.host.clone()
        }
    }
}

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s<>"']+"#).unwrap());
// Trailing punctuation that share texts often glue onto the URL.
static TRAILING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[).,;:!?\]}>]+$").unwrap());
static HOST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://(?:[^/?#@]*@)?(\[[^\]]+]|[^/?#:]+)").unwrap());

/// The first http(s) URL in arbitrary text, e.g.
/// `"Olha isso https://youtu.be/abc?si=x !"` gives `https://youtu.be/abc?si=x`.
/// A bare "youtu.be/abc" gets https:// added.
pub fn parse(text: &str) -> Option<SharedLink> {
    let text = text.trim();
    let owned;
    let text = if !text.contains("://") && !text.contains(char::is_whitespace) && text.contains('.')
    {
        owned = format!("https://{text}");
        owned.as_str()
    } else {
        text
    };
    let raw = URL_RE.find(text)?.as_str();
    let raw = TRAILING_RE.replace(raw, "").to_string();
    let host = host_of(&raw)?;
    let platform = detect(&host);
    Some(SharedLink {
        url: raw,
        host,
        platform,
    })
}

/// The lowercase host of an http(s) URL.
pub fn host_of(url: &str) -> Option<String> {
    let h = HOST_RE.captures(url)?.get(1)?.as_str().to_lowercase();
    (!h.is_empty()).then_some(h)
}

/// The platform of a host (lookalike domains do not match).
pub fn detect(host: &str) -> Platform {
    let h = host.to_lowercase();
    let is = |domain: &str| h == domain || h.ends_with(&format!(".{domain}"));
    if is("youtube.com") || is("youtu.be") || is("youtube-nocookie.com") {
        Platform::YouTube
    } else if is("instagram.com") || is("instagr.am") {
        Platform::Instagram
    } else if is("threads.net") || is("threads.com") {
        Platform::Threads
    } else if is("tiktok.com") {
        Platform::TikTok
    } else if is("kwai.com") || is("kw.ai") || is("kwai.net") {
        Platform::Kwai
    } else if is("x.com") || is("twitter.com") || is("t.co") {
        Platform::X
    } else if is("facebook.com") || is("fb.watch") || is("fb.com") {
        Platform::Facebook
    } else if is("soundcloud.com") || is("snd.sc") {
        Platform::SoundCloud
    } else if is("spotify.com") || is("spotify.link") {
        Platform::Spotify
    } else if is("deezer.com") || is("deezer.page.link") || is("dzr.page.link") {
        Platform::Deezer
    } else if is("music.apple.com") {
        Platform::AppleMusic
    } else {
        Platform::Generic
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_pages() {
        let p = |u: &str| parse(u).unwrap().is_playlist_page();
        assert!(p(
            "https://youtube.com/playlist?list=PLfP6i5T0-DkLrHqanmCrOs28G-WDHgZzN"
        ));
        assert!(p(
            "https://music.youtube.com/playlist?list=OLAK5uy_abc&si=x"
        ));
        assert!(p("https://www.youtube.com/playlist?list=PL1"));
        assert!(!p("https://www.youtube.com/watch?v=abc&list=PL1"));
        assert!(!p("https://youtu.be/abc?list=PL1"));
        assert!(!p("https://example.com/playlist?list=PL1"));
        assert!(!p("https://www.youtube.com/playlist"));
    }

    #[test]
    fn finds_url_in_text() {
        let l = parse("Olha isso https://youtu.be/abc?si=x !").unwrap();
        assert_eq!(l.url, "https://youtu.be/abc?si=x");
        assert_eq!(l.platform, Platform::YouTube);
    }

    #[test]
    fn strips_trailing_punctuation() {
        let l = parse("(see https://www.tiktok.com/@a/video/1).").unwrap();
        assert_eq!(l.url, "https://www.tiktok.com/@a/video/1");
        assert_eq!(l.platform, Platform::TikTok);
    }

    #[test]
    fn bare_host_gets_scheme() {
        let l = parse("youtu.be/dQw4w9WgXcQ").unwrap();
        assert_eq!(l.url, "https://youtu.be/dQw4w9WgXcQ");
    }

    #[test]
    fn youtube_music_prefers_audio() {
        let l = parse("https://music.youtube.com/watch?v=dyVCd0MkCcw").unwrap();
        assert_eq!(l.platform, Platform::YouTube);
        assert!(l.prefers_audio());
        assert!(!l.is_music_service());
        assert_eq!(l.source_label(), "YouTube Music");
    }

    #[test]
    fn music_services() {
        for (u, p) in [
            (
                "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
                Platform::Spotify,
            ),
            ("https://www.deezer.com/br/track/3135556", Platform::Deezer),
            (
                "https://music.apple.com/us/album/x/1?i=2",
                Platform::AppleMusic,
            ),
        ] {
            let l = parse(u).unwrap();
            assert_eq!(l.platform, p, "{u}");
            assert!(l.is_music_service());
            assert!(l.prefers_audio());
        }
    }

    #[test]
    fn hosts() {
        assert_eq!(detect("m.facebook.com"), Platform::Facebook);
        assert_eq!(detect("notyoutube.com"), Platform::Generic);
        assert_eq!(detect("x.com"), Platform::X);
        assert_eq!(
            host_of("https://user@Example.COM:8080/x"),
            Some("example.com".into())
        );
    }

    #[test]
    fn rejects_text_without_url() {
        assert!(parse("nothing here").is_none());
    }
}
