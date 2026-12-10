// Tests of the built-in remuxer. Inputs are made with ffmpeg and results
// checked with ffprobe; those tests are skipped when ffmpeg is missing.

use super::*;
use crate::testutil::temp_dir;
use std::process::Command;

fn have_ffmpeg() -> bool {
    let ok = |b: &str| {
        Command::new(b)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    let have = ok("ffmpeg") && ok("ffprobe");
    if !have {
        eprintln!("ffmpeg/ffprobe not found: skipped");
    }
    have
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

/// (codec names, duration in seconds) of a file.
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

/// Decodes the whole file; returns ffmpeg's error output.
fn decode_errors(p: &Path) -> String {
    let o = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(p)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn segments(dir: &Path, playlist: &str) -> Vec<PathBuf> {
    std::fs::read_to_string(dir.join(playlist))
        .expect("playlist")
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| dir.join(l.trim()))
        .collect()
}

fn assert_close(d: f64, want: f64) {
    assert!((d - want).abs() < 0.3, "duration {d}, want {want}");
}

#[test]
fn sniff_formats() {
    assert_eq!(sniff(b"\0\0\0\x18ftypisom"), SegmentFormat::Fmp4);
    assert_eq!(sniff(b"\0\0\0\x18moof...."), SegmentFormat::Fmp4);
    assert_eq!(sniff(&[0xFF, 0xF1, 0x50, 0x80]), SegmentFormat::Adts);
    let mut id3 = b"ID3\x04\0\0\0\0\0\x02xx".to_vec();
    id3.extend_from_slice(&[0xFF, 0xF1, 0, 0]);
    assert_eq!(sniff(&id3), SegmentFormat::Adts);
    assert_eq!(sniff(&[0x47, 0x40, 0, 0x10]), SegmentFormat::Ts);
    // A TS behind a fake PNG header.
    let mut junk = b"\x89PNG\r\n\x1a\n0000".to_vec();
    for _ in 0..3 {
        let mut p = vec![0u8; 188];
        p[0] = 0x47;
        junk.extend_from_slice(&p);
    }
    assert_eq!(sniff(&junk), SegmentFormat::Ts);
    assert_eq!(sniff(b"\x1aE\xdf\xa3webm"), SegmentFormat::Unknown);
}

#[test]
fn ts_segments_with_audio() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-ts");
    ff(
        &d,
        &format!("{SRC} -c:v libx264 -g 25 -c:a aac -f hls -hls_time 1 -hls_list_size 0 v.m3u8"),
    );
    let segs = segments(&d, "v.m3u8");
    assert!(segs.len() >= 3);
    // Junk before the first segment's packets, as some sites do.
    let mut first = b"\x89PNG\r\n\x1a\n".to_vec();
    first.extend(std::fs::read(&segs[0]).unwrap());
    std::fs::write(&segs[0], first).unwrap();
    let r = Rendition {
        init: None,
        format: sniff_file(&segs[0]).unwrap(),
        segments: segs,
    };
    assert_eq!(r.format, SegmentFormat::Ts);
    let out = d.join("out.mp4");
    let st = remux_hls(&r, None, &out, &CancelToken::new()).unwrap();
    assert_eq!(st.video_frames, 100);
    assert!(st.audio_frames > 150);
    let (codecs, dur) = probe(&out);
    assert_eq!(codecs, ["h264", "aac"]);
    assert_close(dur, 4.0);
    assert_eq!(decode_errors(&out), "");
}

#[test]
fn hevc_ts_is_remuxed() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-hevc");
    ff(
        &d,
        "-f lavfi -i testsrc=duration=2:size=320x240:rate=25 -c:v libx265 -x265-params log-level=error -f mpegts v.ts",
    );
    let out = d.join("out.mp4");
    let st = remux(&d.join("v.ts"), &out, &CancelToken::new()).unwrap();
    assert_eq!(st.video_frames, 50);
    let (codecs, dur) = probe(&out);
    assert_eq!(codecs, ["hevc"]);
    assert_close(dur, 2.0);
    assert_eq!(decode_errors(&out), "");
}

#[test]
fn fmp4_video_with_separate_ts_audio() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-fmp4");
    ff(
        &d,
        &format!(
            "{SRC} -map 0:v -c:v libx264 -g 25 -f hls -hls_time 1 -hls_list_size 0 -hls_segment_type fmp4 \
             -hls_fmp4_init_filename init.mp4 v.m3u8"
        ),
    );
    ff(
        &d,
        &format!("{SRC} -map 1:a -c:a aac -f hls -hls_time 1 -hls_list_size 0 a.m3u8"),
    );
    let video = Rendition {
        init: Some(d.join("init.mp4")),
        segments: segments(&d, "v.m3u8"),
        format: SegmentFormat::Fmp4,
    };
    let audio = Rendition {
        init: None,
        segments: segments(&d, "a.m3u8"),
        format: SegmentFormat::Ts,
    };
    let out = d.join("out.mp4");
    let st = remux_hls(&video, Some(&audio), &out, &CancelToken::new()).unwrap();
    assert_eq!(st.video_frames, 100);
    let (codecs, dur) = probe(&out);
    assert_eq!(codecs, ["h264", "aac"]);
    assert_close(dur, 4.0);
    assert_eq!(decode_errors(&out), "");
}

#[test]
fn packed_audio_rendition() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-adts");
    ff(
        &d,
        &format!("{SRC} -map 0:v -c:v libx264 -g 25 -f hls -hls_time 1 -hls_list_size 0 v.m3u8"),
    );
    ff(
        &d,
        &format!(
            "{SRC} -map 1:a -c:a aac -f segment -segment_time 1 -segment_format adts a%03d.aac"
        ),
    );
    let mut a: Vec<PathBuf> = std::fs::read_dir(&d)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "aac"))
        .collect();
    a.sort();
    assert_eq!(sniff_file(&a[0]).unwrap(), SegmentFormat::Adts);
    let video = Rendition {
        init: None,
        segments: segments(&d, "v.m3u8"),
        format: SegmentFormat::Ts,
    };
    let audio = Rendition {
        init: None,
        segments: a,
        format: SegmentFormat::Adts,
    };
    let out = d.join("out.mp4");
    remux_hls(&video, Some(&audio), &out, &CancelToken::new()).unwrap();
    let (codecs, dur) = probe(&out);
    assert_eq!(codecs, ["h264", "aac"]);
    assert_close(dur, 4.0);
}

#[test]
fn discontinuity_is_stitched() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-disc");
    ff(
        &d,
        &format!("{SRC} -c:v libx264 -g 25 -c:a aac -f mpegts a.ts"),
    );
    ff(
        &d,
        &format!("{SRC} -c:v libx264 -g 25 -c:a aac -f mpegts b.ts"),
    );
    let r = Rendition {
        init: None,
        segments: vec![d.join("a.ts"), d.join("b.ts")],
        format: SegmentFormat::Ts,
    };
    let out = d.join("out.mp4");
    let st = remux_hls(&r, None, &out, &CancelToken::new()).unwrap();
    assert_eq!(st.video_frames, 200);
    let (_, dur) = probe(&out);
    assert_close(dur, 8.0);
}

#[test]
fn merge_video_and_audio_files() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-merge");
    ff(&d, &format!("{SRC} -map 0:v -c:v libx264 v.mp4"));
    ff(&d, &format!("{SRC} -map 1:a -c:a aac a.m4a"));
    ff(
        &d,
        &format!("{SRC} -map 0:v -c:v libx264 -movflags frag_keyframe+empty_moov vf.mp4"),
    );
    for v in ["v.mp4", "vf.mp4"] {
        let out = d.join(format!("out-{v}"));
        let st = merge(&d.join(v), &d.join("a.m4a"), &out, &CancelToken::new()).unwrap();
        assert_eq!(st.video_frames, 100, "{v}");
        let (codecs, dur) = probe(&out);
        assert_eq!(codecs, ["h264", "aac"], "{v}");
        assert_close(dur, 4.0);
        assert_eq!(decode_errors(&out), "", "{v}");
    }
}

#[test]
fn audio_with_tags_and_cover() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-audio");
    ff(&d, &format!("{SRC} -c:v libx264 -c:a aac av.mp4"));
    ff(&d, "-f lavfi -i color=red:size=64x64 -frames:v 1 cover.jpg");
    let out = d.join("song.m4a");
    let tags = Tags {
        title: "Song".into(),
        artist: "Band".into(),
        album: "Album".into(),
        track: 3,
        cover: Some(std::fs::read(d.join("cover.jpg")).unwrap()),
        ..Tags::default()
    };
    let st = remux_audio(&d.join("av.mp4"), &out, Some(tags), &CancelToken::new()).unwrap();
    assert_eq!(st.video_frames, 0);
    let o = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format_tags=title,artist,album,track",
            "-of",
            "csv=p=0",
        ])
        .arg(&out)
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&o.stdout);
    for want in ["Song", "Band", "Album", "3"] {
        assert!(s.contains(want), "{s}");
    }
    let (codecs, dur) = probe(&out);
    assert_eq!(codecs[0], "aac");
    assert_eq!(
        codecs.get(1).map(String::as_str),
        Some("mjpeg"),
        "cover shows as an attached picture"
    );
    assert_close(dur, 4.0);
}

#[test]
fn webm_needs_ffmpeg() {
    let d = temp_dir("remux-webm");
    let p = d.join("a.webm");
    std::fs::write(&p, b"\x1aE\xdf\xa3\x01\0\0\0\0\0\0\x1fB\x86\x81\x01").unwrap();
    let e = remux(&p, &d.join("o.mp4"), &CancelToken::new()).unwrap_err();
    assert!(e.to_string().contains("needs ffmpeg"), "{e}");
}

#[test]
fn canceled_remux_stops() {
    if !have_ffmpeg() {
        return;
    }
    let d = temp_dir("remux-cancel");
    ff(&d, &format!("{SRC} -c:v libx264 -c:a aac -f mpegts a.ts"));
    let c = CancelToken::new();
    c.cancel(crate::CancelReason::Canceled);
    let e = remux(&d.join("a.ts"), &d.join("o.mp4"), &c).unwrap_err();
    assert!(e.cancel_reason().is_some(), "{e}");
}
