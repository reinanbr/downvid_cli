use super::*;
use crate::testutil::{Reply, Req, serve};
use std::sync::Arc;

#[test]
fn extract_page_finds_candidates() {
    // Port of the Go TestExtractPage.
    let base = Url::parse("https://site.example/watch/123").unwrap();
    let doc = r#"<html><head>
<title>Fallback title</title>
<meta property="og:title" content="Meu &amp; vídeo">
<meta property="og:image" content="/thumb.jpg">
<meta property="og:video:secure_url" content="https://cdn.example/og.mp4">
</head><body>
<video src="/media/direct.mp4" poster="/p.jpg"><source src="clip.webm" type="video/webm"></video>
<iframe src="//player.example/embed/9"></iframe>
<iframe src="https://googleads.g.doubleclick.net/x"></iframe>
<script>
var cfg = {"hls":"https:\/\/stream.example\/v\/master.m3u8?token=abc&exp=1","n":1};
player.setup({file: '/hls/rel/index.m3u8'});
var enc = "https%3A%2F%2Fenc.example%2Fa%2Fb.m3u8%3Fx%3D1";
var uni = "https://uni.example/v.mp4";
</script>
<a href="https://site.example/page.html">not media</a>
</body></html>"#;
    let info = extract_page(doc, &base);
    assert_eq!(info.title, "Meu & vídeo");
    assert_eq!(info.thumbnail, "https://site.example/thumb.jpg");
    let got: Vec<&str> = info.candidates.iter().map(|c| c.url.as_str()).collect();
    for want in [
        "https://cdn.example/og.mp4",
        "https://site.example/media/direct.mp4",
        "https://site.example/watch/clip.webm", // filtered later by resolve()
        "https://stream.example/v/master.m3u8?token=abc&exp=1",
        "https://site.example/hls/rel/index.m3u8",
        "https://enc.example/a/b.m3u8?x=1",
        "https://uni.example/v.mp4",
    ] {
        assert!(got.contains(&want), "missing {want} in {got:?}");
    }
    assert!(!got.contains(&"https://site.example/page.html"));
    assert_eq!(
        info.iframes,
        [
            "https://player.example/embed/9",
            "https://googleads.g.doubleclick.net/x"
        ]
    );
    assert!(skip_iframe(&info.iframes[1]));
    assert!(!skip_iframe(&info.iframes[0]));
    let og = info
        .candidates
        .iter()
        .find(|c| c.url.ends_with("og.mp4"))
        .unwrap();
    assert_eq!(
        (og.source.as_str(), og.hint.as_str()),
        ("meta", "og:video:secure_url")
    );
}

#[test]
fn finds_candidates_everywhere() {
    let doc = r#"<html><head><title>Fallback &amp; title</title>
<meta property="og:title" content="My &quot;Video&quot;">
<meta property="og:image" content="/thumb.jpg">
<meta property="og:video" content="https://cdn.e.com/og.mp4">
</head><body>
<video src="/v/main.mp4" poster="p.jpg"><source src="hls/master.m3u8"></video>
<link rel="preload" as="video" href="/pre.mp4">
<script>var cfg = {"file":"https:\/\/cdn.e.com\/js.m3u8?token=1"}; var r = "/rel/clip.m4v";</script>
<a href="/player?src=https%3A%2F%2Fcdn.e.com%2Fenc.mp4&x=1">x</a>
<script type="application/ld+json">{"contentUrl":"https://cdn.e.com/ld.mp4"}</script>
</body></html>"#;
    let base = Url::parse("https://www.e.com/page/1").unwrap();
    let i = extract_page(doc, &base);
    assert_eq!(i.title, "My \"Video\"");
    let urls: Vec<&str> = i.candidates.iter().map(|c| c.url.as_str()).collect();
    for want in [
        "https://cdn.e.com/og.mp4",
        "https://www.e.com/v/main.mp4",
        "https://www.e.com/page/hls/master.m3u8",
        "https://www.e.com/pre.mp4",
        "https://cdn.e.com/js.m3u8?token=1",
        "https://www.e.com/rel/clip.m4v",
        "https://cdn.e.com/enc.mp4",
        "https://cdn.e.com/ld.mp4",
    ] {
        assert!(urls.contains(&want), "missing {want} in {urls:?}");
    }
}

#[test]
fn title_fallback_and_entities() {
    let base = Url::parse("https://e.com/").unwrap();
    let i = extract_page("<title> A &#38; B &#x2F; C </title>", &base);
    assert_eq!(i.title, "A & B / C");
    assert_eq!(unescape_html("&unknown; &lt;x&gt;"), "&unknown; <x>");
}

#[test]
fn ignores_blob_data_and_empty_iframes() {
    let base = Url::parse("https://e.com/").unwrap();
    let i = extract_page(
        r#"<video src="blob:https://e.com/1"></video><source src="data:video/mp4;base64,AA"><iframe src=""></iframe>"#,
        &base,
    );
    assert!(i.candidates.is_empty());
    assert!(i.iframes.is_empty());
}

#[test]
fn media_extension_and_sniffer_filter() {
    assert!(has_media_ext("https://e.com/a/b.MP4?x=1"));
    assert!(!has_media_ext("https://e.com/a.mp4x"));
    // Port of the Go TestLooksLikeMedia.
    for u in [
        "https://a/b/master.m3u8",
        "https://a/v.mp4?x=1",
        "https://a/p?format=m3u8",
        "https://a/x.m3u8/seg",
        "https://a/V.MP4",
    ] {
        assert!(looks_like_media(u), "{u}");
    }
    for u in [
        "https://a/app.js",
        "https://a/img.png",
        "https://a/mp4-guide.html",
    ] {
        assert!(!looks_like_media(u), "{u}");
    }
}

#[test]
fn request_json_accepts_nulls() {
    let r: Request = serde_json::from_str(
        r#"{"pageUrl":"https://e.com/p","candidates":null,"headers":{"referer":null,"cookie":"a=1"},"skipPage":true}"#,
    )
    .unwrap();
    assert_eq!(r.page_url, "https://e.com/p");
    assert!(r.candidates.is_empty() && r.skip_page);
    assert_eq!(r.headers.cookie, "a=1");
    let r: Request = serde_json::from_str(
        r#"{"candidates":[{"url":"https://e.com/a.m3u8","source":"webview","hint":null}]}"#,
    )
    .unwrap();
    assert_eq!(r.candidates[0].source, "webview");
    let j = serde_json::to_value(Candidate::new("u", "html")).unwrap();
    assert_eq!(j, serde_json::json!({"url": "u", "source": "html"}));
}

#[test]
fn shorten_and_hide_small() {
    assert_eq!(shorten("abc", 5), "abc");
    assert_eq!(shorten("abcdef", 4), "abc\u{2026}");
    let mut a = MediaOption::new(Kind::Mp4, "a");
    a.small = true;
    a.size = Some(10);
    let mut b = MediaOption::new(Kind::Mp4, "b");
    b.height = 720;
    let mut c = MediaOption::new(Kind::Hls, "c");
    c.height = 1080;
    let mut v = vec![a.clone(), b, c];
    hide_small(&mut v);
    assert_eq!(
        v.iter().map(|o| o.url.as_str()).collect::<Vec<_>>(),
        ["c", "b"]
    );
    // Only small options: kept.
    let mut v = vec![a];
    hide_small(&mut v);
    assert_eq!(v.len(), 1);
}

const MASTER: &str = "#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,CODECS=\"hvc1.1.6.L93,mp4a.40.2\"
v720h.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"
v720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"
v360.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"
audio.m3u8
";
const MEDIA: &str = "#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
s0.ts
#EXTINF:10,
s1.ts
#EXT-X-ENDLIST
";
const DRM: &str = "#EXTM3U
#EXT-X-TARGETDURATION:10
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\"
#EXTINF:10,
s0.ts
#EXT-X-ENDLIST
";
const LIVE: &str = "#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
s0.ts
";

fn site(req: &Req) -> Reply {
    let plain = |b: &str, ct: &'static str| Reply::Plain {
        body: Arc::new(b.as_bytes().to_vec()),
        content_type: ct,
    };
    let ranged = |n: usize, ct: &'static str| Reply::Ranged {
        body: Arc::new(vec![0; n]),
        content_type: ct,
        rate: 0,
    };
    const M3U8: &str = "application/vnd.apple.mpegurl";
    match req.path.as_str() {
        "/page" => plain(
            r#"<html><head><meta property="og:title" content="Test page"></head><body>
<video src="/big.mp4"></video>
<video src="/preview.mp4"></video>
<source src="/clip.webm">
<script>var a = "/hls/master.m3u8"; var b = "/hls/v720.m3u8"; var c = "/drm.m3u8"; var d = "/live.m3u8";</script>
<iframe src="/frame"></iframe>
</body></html>"#,
            "text/html; charset=utf-8",
        ),
        "/frame" => plain(r#"<video src="/framed.mp4"></video>"#, "text/html"),
        "/big.mp4" => ranged(2 << 20, "video/mp4"),
        "/preview.mp4" => ranged(100 << 10, "video/mp4"),
        "/framed.mp4" if req.header("referer").ends_with("/frame") => ranged(3 << 20, "video/mp4"),
        "/framed.mp4" => Reply::Status(403),
        "/clip.webm" => ranged(2 << 20, "video/webm"),
        "/hls/master.m3u8" => plain(MASTER, M3U8),
        "/hls/v720.m3u8" | "/hls/v720h.m3u8" | "/hls/v360.m3u8" => plain(MEDIA, M3U8),
        "/drm.m3u8" => plain(DRM, M3U8),
        "/live.m3u8" => plain(LIVE, M3U8),
        "/direct" => ranged(2 << 20, "video/mp4"),
        _ => Reply::Status(404),
    }
}

#[test]
fn extract_resolves_a_page() {
    let srv = serve(site);
    let res = extract(
        &Request::new(format!("{}/page", srv.url)),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(res.title, "Test page");
    let opts: Vec<(&str, &str, bool)> = res
        .options
        .iter()
        .map(|o| (o.url.rsplit('/').next().unwrap(), o.label.as_str(), o.small))
        .collect();
    assert_eq!(
        opts,
        [
            ("big.mp4", "MP4 \u{b7} big.mp4", false),
            ("preview.mp4", "MP4 \u{b7} preview.mp4", true),
            ("v720.m3u8", "HLS 720p \u{b7} 1.5 Mbps", false),
            ("v360.m3u8", "HLS 360p \u{b7} 0.8 Mbps", false),
            ("framed.mp4", "MP4 \u{b7} framed.mp4", false),
        ],
        "{:#?}",
        res.options
    );
    let ids: Vec<&str> = res.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["o0", "o1", "o2", "o3", "o4"]);
    let hls720 = &res.options[2];
    assert_eq!(hls720.duration, 20.0);
    assert_eq!(hls720.size, Some(1_500_000 / 8 * 20));
    assert!(hls720.group.ends_with("/hls/master.m3u8"));
    assert_eq!(
        hls720.referer.as_deref(),
        Some(format!("{}/page", srv.url).as_str())
    );
    let framed = &res.options[4];
    assert_eq!(framed.source, "iframe");
    assert!(framed.referer.as_deref().unwrap().ends_with("/frame"));
    assert_eq!(framed.size, Some(3 << 20));

    let skipped: Vec<(&str, &str)> = res
        .skipped
        .iter()
        .map(|s| (s.url.rsplit('/').next().unwrap(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                "clip.webm",
                "format video/webm cannot be saved as MP4 without re-encoding"
            ),
            ("drm.m3u8", "DRM-protected (SAMPLE-AES)"),
            ("live.m3u8", "live stream (not supported)"),
        ]
    );

    let p = probe(&format!("{}/page", srv.url), &CancelToken::new()).unwrap();
    let urls: Vec<&str> = p
        .options
        .iter()
        .map(|o| o.url.rsplit('/').next().unwrap())
        .collect();
    assert_eq!(urls, ["v720.m3u8", "v360.m3u8", "framed.mp4", "big.mp4"]);
}

#[test]
fn direct_media_url_is_the_only_candidate() {
    let srv = serve(site);
    let res = extract(
        &Request::new(format!("{}/direct", srv.url)),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(res.options.len(), 1);
    assert_eq!(res.options[0].source, "direct");
    assert_eq!(res.options[0].size, Some(2 << 20));
}

#[test]
fn candidates_only_and_page_errors() {
    let srv = serve(site);
    let mut req = Request::new(format!("{}/missing", srv.url));
    // The page fails and there is nothing else: the error is returned.
    let e = extract(&req, &CancelToken::new()).unwrap_err();
    assert_eq!(e.http_status(), Some(404));
    // With extra candidates the page error is ignored.
    let mut c = Candidate::new(format!("{}/framed.mp4", srv.url), "webview");
    c.referer = format!("{}/frame", srv.url);
    req.candidates.push(c);
    let res = extract(&req, &CancelToken::new()).unwrap();
    assert_eq!(res.options.len(), 1);
    assert_eq!(res.options[0].source, "webview");
    // skip_page does not fetch the page at all.
    req.skip_page = true;
    req.page_url = format!("{}/page", srv.url);
    let res = extract(&req, &CancelToken::new()).unwrap();
    assert_eq!(res.title, "");
    assert_eq!(res.options.len(), 1);
}

#[test]
fn canceled_extract_stops() {
    let srv = serve(site);
    let c = CancelToken::new();
    c.cancel(crate::CancelReason::Canceled);
    let e = extract(&Request::new(format!("{}/page", srv.url)), &c).unwrap_err();
    assert!(e.cancel_reason().is_some(), "{e}");
}
