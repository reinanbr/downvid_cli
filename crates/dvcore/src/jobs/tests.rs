// Ports of the Go jobs tests (manager_test.go, changes_test.go).

use super::*;
use crate::testutil::{Reply, random_data, serve, temp_dir};
use std::sync::atomic::{AtomicU64, Ordering};

/// Serves `data` with Range support at about 3 MB/s per connection.
/// `fresh` counts requests that start at byte 0 (the probe aside), that
/// is, downloads that did not resume.
fn slow_server(data: Arc<Vec<u8>>, fresh: Arc<AtomicU64>) -> crate::testutil::Server {
    serve(move |r| {
        let range = r.header("range");
        if range != "bytes=0-0" && (range.is_empty() || range.starts_with("bytes=0-")) {
            fresh.fetch_add(1, Ordering::Relaxed);
        }
        Reply::Ranged {
            body: data.clone(),
            content_type: "video/mp4",
            rate: 3 << 20,
        }
    })
}

fn manager(dir: Option<&Path>, max_jobs: usize) -> Manager {
    let limits = Limits {
        max_jobs,
        connections: 2,
        ..Limits::default()
    };
    Manager::new(ManagerConfig {
        state_dir: dir.map(Path::to_path_buf),
        ffmpeg: None,
        limits,
    })
    .unwrap()
    .0
}

fn wait_state(m: &Manager, id: JobId, want: State, timeout: Duration) -> Status {
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        if let Some(s) = m.status(id)
            && s.state == want
        {
            return s;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("job {id}: {:?}, want {want:?}", m.status(id));
}

use std::path::Path;

#[test]
fn queue_pause_resume_cancel_persist() {
    let dir = temp_dir("jobs-queue");
    let m = manager(Some(&dir), 1);
    let data = Arc::new(random_data(8 << 20));
    let served = Arc::new(AtomicU64::new(0));
    let srv = slow_server(data.clone(), served.clone());

    let (out1, out2) = (dir.join("a.mp4"), dir.join("b.mp4"));
    let meta = |t: &str, p: &str| Meta {
        title: t.into(),
        page_url: p.into(),
        ..Meta::default()
    };
    let id1 = m
        .start(
            Request::new(Kind::Mp4, &srv.url, &out1),
            meta("A", "https://x/a"),
            None,
        )
        .unwrap();
    let id2 = m
        .start(
            Request::new(Kind::Mp4, &srv.url, &out2),
            meta("B", ""),
            None,
        )
        .unwrap();

    // Concurrency 1: the second waits in the queue.
    wait_state(&m, id1, State::Running, Duration::from_secs(1));
    assert_eq!(
        wait_state(&m, id2, State::Queued, Duration::from_secs(1))
            .meta
            .title,
        "B"
    );

    // Pause mid-way: partial data kept, the queue moves on.
    std::thread::sleep(Duration::from_millis(400));
    assert!(m.pause(id1));
    let paused = wait_state(&m, id1, State::Paused, Duration::from_secs(3));
    wait_state(&m, id2, State::Running, Duration::from_secs(1));
    assert!(
        run::suffixed(&out1, ".dvstate").exists(),
        "resume state kept after pause"
    );
    assert!(paused.event.bytes > 0);

    // Cancel the second: its partial files are removed.
    assert!(m.cancel(id2));
    wait_state(&m, id2, State::Canceled, Duration::from_secs(3));
    assert!(!out2.exists(), "partial file removed after cancel");

    // The app is killed and reopened: reload from jobs.json.
    m.shutdown();
    let (m, st) = Manager::new(ManagerConfig {
        state_dir: Some(dir.clone()),
        ffmpeg: None,
        limits: Limits {
            max_jobs: 1,
            ..Limits::default()
        },
    })
    .unwrap();
    assert_eq!(st.len(), 2);
    assert_eq!(st[0].id, id2);
    assert_eq!(st[1].state, State::Paused);

    // Resume continues from the partial file.
    served.store(0, Ordering::Relaxed);
    assert!(m.resume(id1));
    wait_state(&m, id1, State::Done, Duration::from_secs(20));
    assert!(fs::read(&out1).unwrap() == *data, "resumed file differs");
    assert_eq!(
        served.load(Ordering::Relaxed),
        0,
        "resume started from scratch"
    );
    m.mark_saved(
        id1,
        Saved {
            uri: "content://x/1".into(),
            mime: "video/mp4".into(),
            ..Saved::default()
        },
    );
    let s = wait_state(&m, id1, State::Saved, Duration::from_secs(1));
    assert_eq!(s.saved.unwrap().uri, "content://x/1");
    m.remove(id2);
    assert_eq!(m.snapshot().len(), 1);
    m.shutdown();
}

#[test]
fn save_failed_retry() {
    let dir = temp_dir("jobs-savefail");
    let m = manager(Some(&dir), 1);
    let data = Arc::new(random_data(64 << 10));
    let served = Arc::new(AtomicU64::new(0));
    let srv = slow_server(data.clone(), served.clone());
    let out = dir.join("v.mp4");
    let id = m
        .start(
            Request::new(Kind::Mp4, &srv.url, &out),
            Meta::default(),
            None,
        )
        .unwrap();
    wait_state(&m, id, State::Done, Duration::from_secs(5));
    assert!(!m.mark_save_failed(id + 100, "x"));
    assert!(m.mark_save_failed(id, "Invalid surrogate in string"));
    let s = wait_state(&m, id, State::Error, Duration::from_secs(1));
    assert!(s.save_failed);
    assert_eq!(s.event.path.as_deref(), Some(out.as_path()));
    assert_eq!(
        s.event.message.as_deref(),
        Some("Could not save to the gallery: Invalid surrogate in string")
    );
    assert!(!m.mark_save_failed(id, "again"), "only done jobs");

    // Restart: the failure and the file path are persisted.
    m.shutdown();
    let m = manager(Some(&dir), 1);
    let st = m.snapshot();
    assert!(
        st.len() == 1 && st[0].state == State::Error && st[0].save_failed,
        "{st:?}"
    );

    // Retry with the file present: back to done, nothing downloaded.
    let before = served.load(Ordering::Relaxed);
    assert!(m.resume(id));
    let s = wait_state(&m, id, State::Done, Duration::from_secs(1));
    assert!(!s.save_failed && s.event.message.is_none());
    assert_eq!(served.load(Ordering::Relaxed), before);

    // Retry with the file gone: downloaded again.
    m.mark_save_failed(id, "boom");
    fs::remove_file(&out).unwrap();
    m.resume(id);
    wait_state(&m, id, State::Done, Duration::from_secs(5));
    assert!(fs::read(&out).unwrap() == *data);
    m.mark_saved(id, Saved::default());
    assert!(!wait_state(&m, id, State::Saved, Duration::from_secs(1)).save_failed);
    m.shutdown();
}

#[test]
fn expired_and_network_states() {
    let gone = serve(|_| Reply::Status(403));
    let dir = temp_dir("jobs-expired");
    let m = manager(None, 4);
    let page = Meta {
        page_url: "https://p/1".into(),
        ..Meta::default()
    };
    // 403 with a page URL: re-extractable, so expired.
    let id = m
        .start(
            Request::new(Kind::Mp4, &gone.url, dir.join("x.mp4")),
            page,
            None,
        )
        .unwrap();
    wait_state(&m, id, State::Expired, Duration::from_secs(3));
    // Without a page URL there is nothing to re-extract: error.
    let id2 = m
        .start(
            Request::new(Kind::Mp4, &gone.url, dir.join("y.mp4")),
            Meta::default(),
            None,
        )
        .unwrap();
    wait_state(&m, id2, State::Error, Duration::from_secs(3));
    // Unreachable host: waiting for the network (retried automatically).
    let id3 = m
        .start(
            Request::new(Kind::Mp4, "http://127.0.0.1:1/v.mp4", dir.join("z.mp4")),
            Meta::default(),
            None,
        )
        .unwrap();
    wait_state(&m, id3, State::Waiting, Duration::from_secs(10));
    assert!(m.pause(id3));
    wait_state(&m, id3, State::Paused, Duration::from_secs(1));
    m.shutdown();
}

#[test]
fn await_returns_only_changes_and_blocks_when_idle() {
    let dir = temp_dir("jobs-await");
    let m = manager(None, 2);
    let data = Arc::new(random_data(1 << 20));
    let srv = slow_server(data, Arc::default());

    let first = m.await_changes(0, Duration::from_secs(1));
    assert!(first.full, "since 0 returns the full list");
    let id = m
        .start(
            Request::new(Kind::Mp4, &srv.url, dir.join("a.mp4")),
            Meta::default(),
            None,
        )
        .unwrap();
    let c = m.await_changes(first.version, Duration::from_secs(1));
    assert!(!c.full && c.jobs.len() == 1 && c.jobs[0].id == id, "{c:?}");

    // Follow the job to the end through await alone.
    let mut since = c.version;
    let until = Instant::now() + Duration::from_secs(20);
    let mut state = State::Queued;
    while state != State::Done && Instant::now() < until {
        let c = m.await_changes(since, Duration::from_secs(5));
        since = c.version;
        if let Some(s) = c.jobs.iter().find(|s| s.id == id) {
            state = s.state;
        }
    }
    assert_eq!(state, State::Done);

    // A change seen early may be reported once more; drain it.
    loop {
        let c = m.await_changes(since, Duration::from_millis(50));
        since = c.version;
        if c.jobs.is_empty() {
            break;
        }
    }

    // Nothing running: await blocks until the timeout.
    let t0 = Instant::now();
    let c = m.await_changes(since, Duration::from_millis(300));
    assert!(t0.elapsed() >= Duration::from_millis(250) && c.jobs.is_empty());

    // A change wakes a waiting await at once.
    let m2 = m.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        m2.remove(id);
    });
    let t0 = Instant::now();
    let c = m.await_changes(since, Duration::from_secs(5));
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(c.removed, [id]);
    h.join().unwrap();
}

#[test]
fn channel_listener_gets_progress_and_done() {
    let dir = temp_dir("jobs-channel");
    let m = manager(None, 2);
    let data = Arc::new(random_data(2 << 20));
    let srv = slow_server(data.clone(), Arc::default());
    let (_, rx) = m
        .start_with_channel(
            Request::new(Kind::Mp4, &srv.url, dir.join("a.mp4")),
            Meta::default(),
        )
        .unwrap();
    let events: Vec<Event> = rx.iter().collect();
    let last = events.last().unwrap();
    assert_eq!(last.kind, EventType::Done);
    assert_eq!(last.size, data.len() as u64);
    assert!(
        events
            .iter()
            .any(|e| e.kind == EventType::Progress && e.bytes > 0)
    );
}

#[test]
fn merge_without_ffmpeg_uses_the_builtin_remuxer() {
    use std::process::Command;
    let ok = |b: &str| {
        Command::new(b)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !ok("ffmpeg") {
        return;
    }
    let dir = temp_dir("jobs-merge");
    let src = "-f lavfi -i testsrc=duration=2:size=160x120:rate=25 -f lavfi -i sine=duration=2";
    for (args, name) in [
        ("-map 0:v -c:v libx264", "v.mp4"),
        ("-map 1:a -c:a aac", "a.m4a"),
    ] {
        let st = Command::new("ffmpeg")
            .current_dir(&dir)
            .args(["-loglevel", "error", "-y"])
            .args(src.split(' '))
            .args(args.split(' '))
            .arg(name)
            .status()
            .unwrap();
        assert!(st.success());
    }
    let v = Arc::new(fs::read(dir.join("v.mp4")).unwrap());
    let a = Arc::new(fs::read(dir.join("a.m4a")).unwrap());
    let srv = serve(move |r| Reply::Ranged {
        body: if r.path.contains("audio") {
            a.clone()
        } else {
            v.clone()
        },
        content_type: "video/mp4",
        rate: 0,
    });
    let m = manager(None, 2);
    let mut req = Request::new(
        Kind::Merge,
        format!("{}/video", srv.url),
        dir.join("out.mp4"),
    );
    req.audio_url = Some(format!("{}/audio", srv.url));
    let id = m.start(req, Meta::default(), None).unwrap();
    let s = wait_state(&m, id, State::Done, Duration::from_secs(10));
    assert!(s.event.size > 0);
    assert!(!dir.join("out.mp4.parts").exists());
}

#[test]
fn json_matches_go() {
    let r: Request = serde_json::from_str(
        r#"{"kind":"merge","url":"u","audioUrl":"","headers":{"referer":"r"},"outPath":"/o.mp4","tmpDir":"",
            "ffmpeg":{"path":"","libraryPath":null},"audioQuality":"320","sourceHls":true,"meta":null}"#,
    )
    .unwrap();
    assert_eq!(r.kind, Kind::Merge);
    assert_eq!(r.audio_url, None);
    assert_eq!(r.audio_quality, Some(AudioQuality::Mp3_320));
    assert!(r.source_hls);
    let s = Status {
        id: 3,
        state: State::Waiting,
        meta: Meta {
            title: "T".into(),
            ..Meta::default()
        },
        event: Event {
            kind: EventType::Waiting,
            total: -1,
            phase: Some(Phase::Downloading),
            message: Some("m".into()),
            ..Event::default()
        },
        job_kind: Kind::Hls,
        created: 1,
        updated: 2,
        ..Status::default()
    };
    let j = serde_json::to_value(&s).unwrap();
    assert_eq!(
        j,
        serde_json::json!({"id":3,"state":"waiting","title":"T","type":"waiting","total":-1,
            "phase":"downloading","message":"m","kind":"hls","created":1,"updated":2})
    );
}
