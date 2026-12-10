// HLS download tests against the local test server. Streams are made with
// ffmpeg and checked with ffprobe; those tests are skipped without ffmpeg.

use super::*;
use crate::testutil::{Reply, serve, temp_dir};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

fn have_ffmpeg() -> bool {
    let ok = |b: &str| {
        Command::new(b)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    ok("ffmpeg") && ok("ffprobe")
}

fn ff(dir: &Path, args: &str) {
    let st = Command::new("ffmpeg")
        .current_dir(dir)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args.split_whitespace())
        .status()
        .expect("ffmpeg");
    assert!(st.success(), "ffmpeg {args}");
}

const SRC: &str =
    "-f lavfi -i testsrc=duration=4:size=320x240:rate=25 -f lavfi -i sine=frequency=440:duration=4";
const TS_HLS: &str =
    "-c:v libx264 -g 25 -c:a aac -f hls -hls_time 1 -hls_list_size 0 -hls_playlist_type vod v.m3u8";

fn probe(p: &Path) -> (Vec<String>, f64) {
    let o = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(p)
        .output()
        .expect("ffprobe");
    let s = String::from_utf8_lossy(&o.stdout);
    let mut codecs = Vec::new();
    let mut dur = 0.0;
    for l in s.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match l.parse::<f64>() {
            Ok(d) => dur = d,
            Err(_) => codecs.push(l.trim_end_matches(',').to_string()),
        }
    }
    (codecs, dur)
}

/// Serves the files of `dir`; paths containing `fail` answer 404. `hits`
/// counts segment requests.
fn serve_dir(
    dir: PathBuf,
    fail: Arc<Mutex<String>>,
    hits: Arc<AtomicU32>,
) -> crate::testutil::Server {
    serve(move |r| {
        let f = fail.lock().unwrap().clone();
        if !f.is_empty() && r.path.contains(&f) {
            return Reply::Status(404);
        }
        if r.path.ends_with(".ts") || r.path.ends_with(".m4s") {
            hits.fetch_add(1, Ordering::Relaxed);
        }
        match fs::read(dir.join(r.path.trim_start_matches('/'))) {
            Ok(b) => Reply::Plain {
                body: Arc::new(b),
                content_type: "application/octet-stream",
            },
            Err(_) => Reply::Status(404),
        }
    })
}

fn request(url: String, d: &Path, ffmpeg: Option<Ffmpeg>) -> HlsRequest {
    let mut r = HlsRequest::new(url, d.join("out.mp4"), d.join("tmp"), &Limits::default());
    r.ffmpeg = ffmpeg;
    r.connections = 3;
    r.retries = 1;
    r
}

#[test]
fn ts_stream_through_master_without_ffmpeg() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("hls-ts");
    ff(&d, &format!("{SRC} {TS_HLS}"));
    fs::write(
        d.join("master.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x120\nlow/v.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=320x240,CODECS=\"avc1.64000d,mp4a.40.2\"\nv.m3u8\n",
    )
    .unwrap();
    let srv = serve_dir(d.clone(), Arc::default(), Arc::default());
    let req = request(format!("{}/master.m3u8", srv.url), &d, None);
    let p = Progress::new();
    let res = download(&req, &p, &CancelToken::new()).unwrap();
    let snap = p.snapshot();
    assert_eq!(snap.segments_done, snap.segments_total);
    assert!(snap.segments_total >= 4);
    assert!(res.size > 0 && res.warning.is_none());
    assert!(!req.tmp_dir.exists(), "tmp dir removed after success");
    let (codecs, dur) = probe(&res.path);
    assert_eq!(codecs, ["h264", "aac"]);
    assert!((dur - 4.0).abs() < 0.3, "{dur}");
}

#[test]
fn fmp4_stream_with_and_without_ffmpeg() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("hls-fmp4");
    ff(
        &d,
        &format!(
            "{SRC} -c:v libx264 -g 25 -c:a aac -f hls -hls_time 1 -hls_list_size 0 -hls_playlist_type vod \
             -hls_segment_type fmp4 -hls_fmp4_init_filename init.mp4 v.m3u8"
        ),
    );
    let srv = serve_dir(d.clone(), Arc::default(), Arc::default());
    for ffmpeg in [Some(Ffmpeg::new("ffmpeg")), None] {
        let req = request(format!("{}/v.m3u8", srv.url), &d, ffmpeg);
        let res = download(&req, &Progress::new(), &CancelToken::new()).unwrap();
        let (codecs, dur) = probe(&res.path);
        assert_eq!(codecs, ["h264", "aac"]);
        assert!((dur - 4.0).abs() < 0.3, "{dur}");
        fs::remove_file(&res.path).unwrap();
    }
}

#[test]
fn aes128_segments_are_decrypted() {
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("hls-aes");
    ff(&d, &format!("{SRC} {TS_HLS}"));
    let key = [3u8; 16];
    fs::write(d.join("key.bin"), key).unwrap();
    let pl = fs::read_to_string(d.join("v.m3u8")).unwrap();
    let mut out = String::new();
    let mut seq = 0u64;
    let mut keyed = false;
    for l in pl.lines() {
        if l.starts_with("#EXTINF") && !keyed {
            out.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n");
            keyed = true;
        }
        if !l.starts_with('#') && !l.is_empty() {
            let plain = fs::read(d.join(l)).unwrap();
            let mut iv = [0u8; 16];
            iv[8..].copy_from_slice(&seq.to_be_bytes());
            let mut buf = plain.clone();
            buf.resize(plain.len() + 16, 0);
            let ct = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
                .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
                .unwrap()
                .to_vec();
            fs::write(d.join(l), ct).unwrap();
            seq += 1;
        }
        out.push_str(l);
        out.push('\n');
    }
    fs::write(d.join("v.m3u8"), out).unwrap();
    let srv = serve_dir(d.clone(), Arc::default(), Arc::default());
    let req = request(format!("{}/v.m3u8", srv.url), &d, None);
    let res = download(&req, &Progress::new(), &CancelToken::new()).unwrap();
    let (codecs, _) = probe(&res.path);
    assert_eq!(codecs, ["h264", "aac"]);
}

#[test]
fn failed_download_resumes_with_finished_segments() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("hls-resume");
    ff(&d, &format!("{SRC} {TS_HLS}"));
    let fail = Arc::new(Mutex::new("v3.ts".to_string()));
    let hits = Arc::new(AtomicU32::new(0));
    let srv = serve_dir(d.clone(), fail.clone(), hits.clone());
    let mut req = request(format!("{}/v.m3u8", srv.url), &d, None);
    req.connections = 1;
    let e = download(&req, &Progress::new(), &CancelToken::new()).unwrap_err();
    assert_eq!(e.http_status(), Some(404), "{e}");
    assert!(req.tmp_dir.join("v_00000.seg").exists());
    assert_eq!(
        hits.swap(0, Ordering::Relaxed),
        3,
        "segments 0 to 2 fetched"
    );
    fail.lock().unwrap().clear();
    download(&req, &Progress::new(), &CancelToken::new()).unwrap();
    let n = fs::read_to_string(d.join("v.m3u8"))
        .unwrap()
        .lines()
        .filter(|l| l.ends_with(".ts"))
        .count();
    assert_eq!(
        hits.load(Ordering::Relaxed) as usize,
        n - 3,
        "finished segments are not fetched again"
    );
}

#[test]
fn canceled_download_stops() {
    let srv = serve(|_| Reply::Status(500));
    let d = temp_dir("hls-cancel");
    let req = request(format!("{}/v.m3u8", srv.url), &d, None);
    let c = CancelToken::new();
    c.cancel(crate::CancelReason::Paused);
    let e = download(&req, &Progress::new(), &c).unwrap_err();
    assert_eq!(e.cancel_reason(), Some(crate::CancelReason::Paused));
}

#[test]
fn drm_and_live_are_refused() {
    let srv = serve(|r| {
        let body = if r.path.contains("drm") {
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
        } else {
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n"
        };
        Reply::Plain {
            body: Arc::new(body.as_bytes().to_vec()),
            content_type: "application/vnd.apple.mpegurl",
        }
    });
    let d = temp_dir("hls-drm");
    for p in ["drm.m3u8", "live.m3u8"] {
        let req = request(format!("{}/{p}", srv.url), &d, None);
        let e = download(&req, &Progress::new(), &CancelToken::new()).unwrap_err();
        assert_eq!(e.code(), crate::ErrorCode::Unsupported, "{p}: {e}");
    }
}
