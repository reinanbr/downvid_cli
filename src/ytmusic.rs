//! YouTube Music search (`downvid music -s`).
//!
//! Uses the InnerTube API that music.youtube.com itself calls, with the
//! "Songs" filter. One request returns title, artists, album, duration,
//! play count and the explicit badge of 20 songs; further pages come from
//! continuation tokens. The album pages, fetched in parallel, add the year
//! and the release type (album, single, EP).
//!
//! yt-dlp is not used here: its flat search gives only titles and IDs, and
//! a full extraction per result would take seconds each. The chosen track is
//! then downloaded through the normal pipeline (yt-dlp extraction, tags).

use std::sync::{Mutex, OnceLock};

use anyhow::{Result, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::net::{self, Headers, HttpStatus};

const API: &str = "https://music.youtube.com/youtubei/v1";

/// The "Songs" filter of the search page.
const SONGS_FILTER: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D";

/// The WEB_REMIX client version sent by default. YouTube accepts versions
/// years old; if it ever refuses this one, the current version is read from
/// music.youtube.com and used instead.
const CLIENT_VERSION: &str = "1.20251201.01.00";

/// Album pages fetched at once (one page of results has 20 songs).
const ALBUM_WORKERS: usize = 20;

/// A song found on YouTube Music.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Track {
    pub video_id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    /// The album's browse ID (`MPREb_…`), used to read its year.
    pub album_id: String,
    /// Seconds; 0 when unknown.
    pub duration: f64,
    /// As YouTube Music shows it: "18M plays".
    pub plays: String,
    pub explicit: bool,
    /// From the album page; empty when unknown.
    pub year: String,
    /// "Album", "Single", "EP"…, from the album page.
    pub release: String,
}

impl Track {
    pub fn url(&self) -> String {
        format!("https://music.youtube.com/watch?v={}", self.video_id)
    }

    pub fn artist(&self) -> String {
        self.artists.join(", ")
    }
}

/// Searches songs: up to `limit` results, in YouTube Music's order.
pub fn search(query: &str, limit: usize) -> Result<Vec<Track>> {
    let body = json!({ "query": query, "params": SONGS_FILTER });
    let (mut tracks, mut next) = parse_search(&call("search", "", &body, 3)?);
    while tracks.len() < limit
        && let Some(token) = next.take()
    {
        let extra = format!("&ctoken={token}&continuation={token}&type=next");
        let Ok(page) = call("search", &extra, &body, 3) else {
            break; // what was found so far is still useful
        };
        let (more, n) = parse_search(&page);
        if more.is_empty() {
            break;
        }
        tracks.extend(more);
        next = n;
    }
    let mut seen = std::collections::HashSet::new();
    tracks.retain(|t| seen.insert(t.video_id.clone()));
    tracks.truncate(limit);
    add_album_details(&mut tracks);
    Ok(tracks)
}

/// One InnerTube call, retried once with the site's current client version
/// if YouTube refuses the built-in one.
fn call(endpoint: &str, extra_query: &str, body: &Value, attempts: u32) -> Result<Value> {
    static LIVE_VERSION: OnceLock<Option<String>> = OnceLock::new();
    let url = format!("{API}/{endpoint}?prettyPrint=false{extra_query}");
    let headers = Headers::from([
        (
            "Origin".to_string(),
            "https://music.youtube.com".to_string(),
        ),
        (
            "Referer".to_string(),
            "https://music.youtube.com/".to_string(),
        ),
    ]);
    let send = |version: &str| {
        let mut b = body.clone();
        // No "gl": YouTube uses the region of the IP, the same that will
        // download the song, so the list only shows what can be played.
        b["context"] = json!({
            "client": { "clientName": "WEB_REMIX", "clientVersion": version, "hl": "en" }
        });
        net::retry(attempts, "YouTube Music", || {
            net::post_json(&url, &headers, &b)
        })
    };
    let version = LIVE_VERSION
        .get()
        .and_then(|v| v.as_deref())
        .unwrap_or(CLIENT_VERSION);
    match send(version) {
        Err(e)
            if e.downcast_ref::<HttpStatus>()
                .is_some_and(|s| matches!(s.code, 400 | 404)) =>
        {
            match LIVE_VERSION.get_or_init(live_client_version) {
                Some(v) if v != version => send(v),
                _ => Err(e),
            }
        }
        r => r,
    }
}

/// The client version music.youtube.com currently uses.
fn live_client_version() -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#""INNERTUBE_CLIENT_VERSION":"([0-9.]+)""#).unwrap());
    // SOCS skips the cookie-consent page served in some regions.
    let headers = Headers::from([("Cookie".to_string(), "SOCS=CAI".to_string())]);
    let (page, _) = net::get_bytes("https://music.youtube.com/", &headers, 4 << 20).ok()?;
    let page = String::from_utf8_lossy(&page);
    re.captures(&page).map(|c| c[1].to_string())
}

/// Every value stored under `key`, depth first: the songs sit inside
/// several layers of tabs, shelves and continuation wrappers whose shape
/// YouTube changes from time to time.
fn collect<'a>(v: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if k == key {
                    out.push(x);
                }
                collect(x, key, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect(x, key, out)),
        _ => {}
    }
}

fn first<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    let mut out = Vec::new();
    collect(v, key, &mut out);
    out.into_iter().next()
}

/// The songs of a search page and the token of the next page.
fn parse_search(v: &Value) -> (Vec<Track>, Option<String>) {
    let mut rows = Vec::new();
    collect(v, "musicResponsiveListItemRenderer", &mut rows);
    let tracks = rows.into_iter().filter_map(parse_row).collect();
    let next = first(v, "nextContinuationData")
        .and_then(|c| c["continuation"].as_str())
        .map(String::from);
    (tracks, next)
}

fn runs(v: &Value) -> Vec<&Value> {
    v["runs"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn column(row: &Value, i: usize) -> &Value {
    &row["flexColumns"][i]["musicResponsiveListItemFlexColumnRenderer"]["text"]
}

fn text_of(v: &Value) -> String {
    runs(v)
        .iter()
        .filter_map(|r| r["text"].as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

fn browse_id(run: &Value) -> &str {
    run["navigationEndpoint"]["browseEndpoint"]["browseId"]
        .as_str()
        .unwrap_or("")
}

/// "3:21" or "1:02:03" → seconds.
fn parse_duration(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(
        parts
            .iter()
            .fold(0.0, |acc, p| acc * 60.0 + p.parse::<f64>().unwrap_or(0.0)),
    )
}

/// One result row. The second column reads
/// "Artist[ & Artist…] • Album • 3:21" (the album may be missing).
fn parse_row(row: &Value) -> Option<Track> {
    let video_id = row["playlistItemData"]["videoId"]
        .as_str()
        .or_else(|| {
            runs(column(row, 0))
                .first()
                .and_then(|r| r["navigationEndpoint"]["watchEndpoint"]["videoId"].as_str())
        })?
        .to_string();
    let title = text_of(column(row, 0));
    if title.is_empty() {
        return None;
    }
    let mut t = Track {
        video_id,
        title,
        ..Default::default()
    };

    // Split the second column at the " • " separators.
    let mut groups: Vec<Vec<&Value>> = vec![Vec::new()];
    for r in runs(column(row, 1)) {
        if r["text"].as_str().is_some_and(|s| s.trim() == "•") {
            groups.push(Vec::new());
        } else {
            groups.last_mut().unwrap().push(r);
        }
    }
    let mut artists_seen = false;
    for g in groups.iter().filter(|g| !g.is_empty()) {
        let text: String = g.iter().filter_map(|r| r["text"].as_str()).collect();
        let text = text.trim();
        if let Some(d) = parse_duration(text) {
            t.duration = d;
        } else if let Some(r) = g.iter().find(|r| browse_id(r).starts_with("MPRE")) {
            t.album = text.to_string();
            t.album_id = browse_id(r).to_string();
        } else if !artists_seen && !matches!(text, "Song" | "Video") {
            // Each linked or plain name, without the " & " / ", " joints.
            t.artists = g
                .iter()
                .filter_map(|r| r["text"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !matches!(*s, "&" | "," | "and"))
                .map(String::from)
                .collect();
            artists_seen = true;
        }
    }

    let columns = row["flexColumns"].as_array().map_or(0, |a| a.len());
    t.plays = (2..columns)
        .map(|i| text_of(column(row, i)))
        .find(|s| s.contains("play"))
        .unwrap_or_default();

    t.explicit = row["badges"].as_array().is_some_and(|b| {
        b.iter().any(|x| {
            let badge = &x["musicInlineBadgeRenderer"];
            badge["icon"]["iconType"].as_str() == Some("MUSIC_EXPLICIT_BADGE")
                || badge["accessibilityData"]["accessibilityData"]["label"].as_str()
                    == Some("Explicit")
        })
    });
    Some(t)
}

/// The release type and year from an album page header: its subtitle reads
/// "Single • 2020" (or, in the older layout, "Album • Artist • 2017").
fn parse_album(v: &Value) -> (String, String) {
    let header =
        first(v, "musicResponsiveHeaderRenderer").or_else(|| first(v, "musicDetailHeaderRenderer"));
    let Some(h) = header else {
        return Default::default();
    };
    let parts: Vec<String> = runs(&h["subtitle"])
        .iter()
        .filter_map(|r| r["text"].as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "•")
        .collect();
    let is_year = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit());
    let year = parts
        .iter()
        .find(|s| is_year(s))
        .cloned()
        .unwrap_or_default();
    let release = parts
        .first()
        .filter(|s| !is_year(s))
        .cloned()
        .unwrap_or_default();
    (release, year)
}

/// Reads each album once, in parallel; a failed page only leaves the year
/// blank.
fn add_album_details(tracks: &mut [Track]) {
    let mut ids: Vec<String> = tracks
        .iter()
        .map(|t| t.album_id.clone())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return;
    }
    let queue = Mutex::new(ids.into_iter());
    let found = Mutex::new(std::collections::HashMap::new());
    std::thread::scope(|s| {
        for _ in 0..ALBUM_WORKERS {
            s.spawn(|| {
                loop {
                    let Some(id) = queue.lock().unwrap().next() else {
                        break;
                    };
                    // Only the year depends on it: one retry at most.
                    let body = json!({ "browseId": id });
                    if let Ok(page) = call("browse", "", &body, 2) {
                        found.lock().unwrap().insert(id, parse_album(&page));
                    }
                }
            });
        }
    });
    let found = found.into_inner().unwrap();
    for t in tracks {
        if let Some((release, year)) = found.get(&t.album_id) {
            t.release = release.clone();
            t.year = year.clone();
        }
    }
}

/// Checks a query before searching.
pub fn check_query(q: &str) -> Result<String> {
    let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
    if q.is_empty() {
        bail!("nothing to search for: downvid music -s \"artist or song\"");
    }
    Ok(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("2:22"), Some(142.0));
        assert_eq!(parse_duration("1:02:03"), Some(3723.0));
        assert_eq!(parse_duration("Bank Account"), None);
        assert_eq!(parse_duration("2:"), None);
        assert_eq!(parse_duration("12"), None);
    }

    #[test]
    fn search_page() {
        let (tracks, next) = parse_search(&fixture("ytmusic_search.json"));
        assert_eq!(tracks.len(), 3);
        assert!(next.is_some_and(|n| !n.is_empty()));

        // A plain (unlinked) artist name.
        assert_eq!(tracks[0].video_id, "jLGPO2SWCJE");
        assert_eq!(tracks[0].artists, ["Conan Doobie"]);
        assert_eq!(tracks[0].album, "Written on the heart");
        assert_eq!(tracks[0].plays, "36 plays");
        assert!(!tracks[0].explicit);

        let explicit = &tracks[1];
        assert_eq!(explicit.title, "Bank Account");
        assert_eq!(explicit.artists, ["DJ Max Star"]);
        assert_eq!(explicit.album_id, "MPREb_25gP5uMuFbX");
        assert_eq!(explicit.duration, 210.0);
        assert!(explicit.explicit);

        let song = &tracks[2];
        assert_eq!(song.video_id, "dyVCd0MkCcw");
        assert_eq!(song.title, "Bank Account (Instrumental)");
        assert_eq!(song.artist(), "B Lou");
        assert_eq!(song.album, "Bank Account");
        assert_eq!(song.duration, 142.0);
        assert_eq!(song.plays, "18M plays");
        assert_eq!(song.url(), "https://music.youtube.com/watch?v=dyVCd0MkCcw");
    }

    #[test]
    fn several_artists_and_no_album() {
        let row = json!({
            "playlistItemData": { "videoId": "abc" },
            "flexColumns": [
                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [ { "text": "Song" } ] } } },
                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                    { "text": "One", "navigationEndpoint": { "browseEndpoint": { "browseId": "UC1" } } },
                    { "text": " & " },
                    { "text": "Two", "navigationEndpoint": { "browseEndpoint": { "browseId": "UC2" } } },
                    { "text": " • " },
                    { "text": "4:05" }
                ] } } }
            ]
        });
        let t = parse_row(&row).unwrap();
        assert_eq!(t.artists, ["One", "Two"]);
        assert_eq!(t.artist(), "One, Two");
        assert!(t.album.is_empty());
        assert_eq!(t.duration, 245.0);
        assert!(t.plays.is_empty());
    }

    #[test]
    fn rows_without_video_are_skipped() {
        let row = json!({ "flexColumns": [] });
        assert!(parse_row(&row).is_none());
    }

    #[test]
    fn album_page() {
        assert_eq!(
            parse_album(&fixture("ytmusic_album.json")),
            ("Single".to_string(), "2020".to_string())
        );
        let old = json!({ "header": { "musicDetailHeaderRenderer": { "subtitle": { "runs": [
            { "text": "Album" }, { "text": " • " }, { "text": "Chief Keef" }, { "text": " • " }, { "text": "2012" }
        ] } } } });
        assert_eq!(parse_album(&old), ("Album".to_string(), "2012".to_string()));
        assert_eq!(parse_album(&json!({})), (String::new(), String::new()));
    }

    #[test]
    fn queries() {
        assert_eq!(check_query("  account   bank ").unwrap(), "account bank");
        assert!(check_query("   ").is_err());
    }
}
