//! The download queue: jobs with states, progress events, persistence,
//! pause/resume/cancel, automatic retries after network errors, and change
//! tracking for clients that long-poll ([`Manager::await_changes`]).
//!
//! Port of the Android core's Go `jobs` package. A [`Manager`] is an
//! instance (not a global), so a server and a library binding can each hold
//! one. Its JSON types match the Go/Kotlin ones field by field.
//!
//! ```no_run
//! use dvcore::jobs::{Manager, ManagerConfig, Meta, Request};
//! use dvcore::model::Kind;
//!
//! let (m, _restored) = Manager::new(ManagerConfig::default())?;
//! let req = Request::new(Kind::Mp4, "https://example.com/v.mp4", "/tmp/v.mp4");
//! let (id, events) = m.start_with_channel(req, Meta::default())?;
//! for ev in events {
//!     println!("{:?} {:.0}%", ev.kind, ev.percent);
//! }
//! let _ = id;
//! # Ok::<(), dvcore::Error>(())
//! ```

mod run;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::cancel::CancelToken;
use crate::config::Limits;
use crate::error::CancelReason;
use crate::error::{Error, Result};
use crate::media::Ffmpeg;
use crate::model::{AudioFormat, AudioQuality, Kind};
use crate::net::Headers;
use crate::progress::Phase;

/// A job id (1, 2, 3...; restored ids continue the sequence).
pub type JobId = i64;

/// A download to run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Request {
    /// mp4, image, merge, audio or hls.
    pub kind: Kind,
    /// The media (or playlist) URL.
    pub url: String,
    /// Separate audio stream or rendition.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_empty_none"
    )]
    pub audio_url: Option<String>,
    /// Request headers.
    pub headers: Headers,
    /// The final file.
    pub out_path: PathBuf,
    /// Scratch space (default: `<out_path>.parts`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmp_dir: Option<PathBuf>,
    /// Cap for each Range request (0 = none).
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub chunk_size: u64,
    /// Parallel connections (0 = the limits' default).
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub connections: usize,
    /// ffmpeg for this job (the manager's current one wins when set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<Ffmpeg>,
    /// Audio jobs: m4a or mp3.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_format: Option<AudioFormat>,
    /// Audio jobs: copy, aac256, 320 or v0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_quality: Option<AudioQuality>,
    /// Audio jobs: the URL is an HLS playlist (read by ffmpeg).
    #[serde(rename = "sourceHls", skip_serializing_if = "is_false")]
    pub source_hls: bool,
    /// Audio jobs: tags and cover.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<crate::music::Meta>,
}

impl Request {
    /// A request with the required fields.
    pub fn new(kind: Kind, url: impl Into<String>, out_path: impl Into<PathBuf>) -> Self {
        Request {
            kind,
            url: url.into(),
            out_path: out_path.into(),
            ..Request::default()
        }
    }
}

/// `""` and `null` both mean "none" (the Go side sends empty strings).
fn de_empty_none<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    let s: Option<String> = Option::deserialize(d)?;
    Ok(s.filter(|s| !s.is_empty()))
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}
fn is_false(v: &bool) -> bool {
    !*v
}

/// What an [`Event`] reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventType {
    /// Running (or queued): counters below.
    #[default]
    Progress,
    /// Finished: `path`, `size`.
    Done,
    /// Paused by the user.
    Paused,
    /// Network trouble: retried automatically.
    Waiting,
    /// Canceled by the user.
    Canceled,
    /// The source link expired: re-extract and [`Manager::replace`].
    Expired,
    /// Failed: `message`.
    Error,
}

/// Progress or outcome of a job.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Event {
    /// The event type.
    #[serde(rename = "type")]
    pub kind: EventType,
    /// Bytes received.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub bytes: u64,
    /// Expected size; -1 while unknown.
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub total: i64,
    /// `total` is an estimate (HLS).
    #[serde(skip_serializing_if = "is_false")]
    pub total_estimate: bool,
    /// 0..=100.
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub percent: f64,
    /// Smoothed speed.
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub speed_bps: f64,
    /// HLS segments finished.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub segments_done: u32,
    /// HLS segments in total.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub segments_total: u32,
    /// queued, downloading, muxing or converting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    /// Done: the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Done: its size.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub size: u64,
    /// Done: duration, when known.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub duration_ms: u64,
    /// Done: something was left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Error, waiting or expired: a readable reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

impl Event {
    fn of(kind: EventType) -> Self {
        Event {
            kind,
            ..Event::default()
        }
    }

    /// Terminal events end the listener's subscription.
    pub fn is_terminal(&self) -> bool {
        !matches!(self.kind, EventType::Progress | EventType::Waiting)
    }
}

/// Job states (persisted).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Waiting for a free slot.
    #[default]
    Queued,
    /// Downloading or converting.
    Running,
    /// Paused by the user; partial data kept.
    Paused,
    /// Network error: retried automatically.
    Waiting,
    /// File ready (waiting to be saved to the gallery, on Android).
    Done,
    /// In the gallery (history).
    Saved,
    /// Failed; [`Manager::resume`] restarts it.
    Error,
    /// The source URL expired: needs a new extraction.
    Expired,
    /// Canceled by the user; partial data removed.
    Canceled,
}

/// What the downloads screen shows; also what re-extraction needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Meta {
    /// Title.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// The shared link (for re-extraction).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub page_url: String,
    /// Which option of the link.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub option_key: String,
    /// Thumbnail URL.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub thumbnail: String,
}

/// Where a finished file was published (Android MediaStore).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Saved {
    /// content:// URI.
    pub uri: String,
    /// File name shown to the user.
    pub display_name: String,
    /// Folder shown to the user.
    pub location: String,
    /// MIME type.
    pub mime: String,
}

/// A persisted job.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Record {
    /// Id.
    pub id: JobId,
    /// State.
    pub state: State,
    /// The request.
    pub req: Request,
    /// Display data.
    pub meta: Meta,
    /// Latest progress or outcome.
    pub last: Event,
    /// Where it was published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<Saved>,
    /// Unix ms.
    pub created: i64,
    /// Unix ms.
    pub updated: i64,
    /// Automatic retries after network errors.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub retries: u32,
    /// Publishing the finished file failed; resume retries the save.
    #[serde(skip_serializing_if = "is_false")]
    pub save_failed: bool,
}

/// A job as clients see it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    /// Id.
    pub id: JobId,
    /// State.
    pub state: State,
    /// Display data.
    #[serde(flatten)]
    pub meta: Meta,
    /// Latest event.
    #[serde(flatten)]
    pub event: Event,
    /// Where it was published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<Saved>,
    /// The request kind.
    #[serde(rename = "kind")]
    pub job_kind: Kind,
    /// Unix ms.
    pub created: i64,
    /// Unix ms.
    pub updated: i64,
    /// Publishing the finished file failed.
    #[serde(skip_serializing_if = "is_false")]
    pub save_failed: bool,
}

/// What [`Manager::await_changes`] returns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Changes {
    /// Pass it back as `since`.
    pub version: i64,
    /// `jobs` is the complete list (replace your copy); otherwise only the
    /// jobs changed since the requested version.
    #[serde(skip_serializing_if = "is_false")]
    pub full: bool,
    /// Changed (or all) jobs, newest first.
    pub jobs: Vec<Status>,
    /// Jobs removed since the requested version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<JobId>,
}

/// Receives a job's events until a terminal one or [`Manager::detach`].
pub type Listener = Box<dyn Fn(&Event) + Send + Sync>;

/// How a [`Manager`] runs.
#[derive(Debug, Clone, Default)]
pub struct ManagerConfig {
    /// Folder of `jobs.json`; `None` keeps jobs in memory only.
    pub state_dir: Option<PathBuf>,
    /// ffmpeg; it overrides the one stored in persisted requests (its path
    /// changes with app updates).
    pub ffmpeg: Option<Ffmpeg>,
    /// Concurrency, file size, TTL and other limits.
    pub limits: Limits,
}

const MAX_NETWORK_RETRIES: u32 = 60;
const HISTORY_LIMIT: usize = 300;
const REMOVED_LIMIT: usize = 1000;

struct JobState {
    rec: Record,
    listener: Option<Listener>,
    cancel: Option<CancelToken>,
    retry: Option<CancelToken>,
    ver: i64,
}

struct Job {
    st: Mutex<JobState>,
}

struct Registry {
    jobs: HashMap<JobId, Arc<Job>>,
    next_id: JobId,
    max_conc: usize,
    ffmpeg: Option<Ffmpeg>,
    dirty: bool,
    closed: bool,
}

struct Versions {
    version: i64,
    removed: HashMap<JobId, i64>,
}

struct Inner {
    reg: Mutex<Registry>,
    vers: Mutex<Versions>,
    changed: Condvar,
    state_dir: Option<PathBuf>,
    limits: Limits,
    closing: CancelToken,
}

/// The download queue. Cheap to clone (shared state); dropping the last
/// clone does not stop running jobs: call [`shutdown`](Self::shutdown).
#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Inner {
    /// A new version; wakes every waiter.
    fn bump(&self) -> i64 {
        let mut v = lock(&self.vers);
        v.version += 1;
        self.changed.notify_all();
        v.version
    }

    fn forgotten(&self, id: JobId) {
        let mut v = lock(&self.vers);
        v.version += 1;
        let ver = v.version;
        v.removed.insert(id, ver);
        if v.removed.len() > REMOVED_LIMIT {
            let mut vs: Vec<i64> = v.removed.values().copied().collect();
            vs.sort_unstable();
            let cut = vs[vs.len() / 2];
            v.removed.retain(|_, rv| *rv > cut);
        }
        self.changed.notify_all();
    }

    fn changed(&self, j: &mut JobState) {
        j.ver = self.bump();
    }

    fn set_dirty(&self) {
        lock(&self.reg).dirty = true;
    }
}

impl JobState {
    /// Calls the listener; terminal events detach it.
    fn deliver(&mut self, ev: &Event) {
        if let Some(l) = &self.listener {
            l(ev);
            if ev.is_terminal() {
                self.listener = None;
            }
        }
    }

    fn status(&self) -> Status {
        let r = &self.rec;
        Status {
            id: r.id,
            state: r.state,
            meta: r.meta.clone(),
            event: r.last.clone(),
            saved: r.saved.clone(),
            job_kind: r.req.kind,
            created: r.created,
            updated: r.updated,
            save_failed: r.save_failed,
        }
    }

    fn stop_retry(&mut self) {
        if let Some(t) = self.retry.take() {
            t.cancel(CancelReason::Canceled);
        }
    }
}

impl Manager {
    /// Loads the persisted jobs (if `state_dir` is set) and resumes the
    /// interrupted ones. Returns the manager and the restored list.
    pub fn new(cfg: ManagerConfig) -> Result<(Manager, Vec<Status>)> {
        let mut recs: Vec<Record> = Vec::new();
        if let Some(dir) = &cfg.state_dir {
            fs::create_dir_all(dir)?;
            if let Ok(b) = fs::read(dir.join("jobs.json")) {
                // An unreadable file starts empty rather than failing.
                recs = serde_json::from_slice(&b).unwrap_or_default();
            }
        }
        let mut jobs = HashMap::new();
        let mut next_id = 0;
        for mut r in recs {
            match r.state {
                State::Running | State::Waiting => r.state = State::Queued,
                State::Done if !r.req.out_path.exists() => {
                    r.state = State::Error;
                    r.last = Event {
                        message: Some("downloaded file not found; try again".into()),
                        ..Event::of(EventType::Error)
                    };
                }
                _ => {}
            }
            next_id = next_id.max(r.id);
            jobs.entry(r.id).or_insert_with(|| {
                Arc::new(Job {
                    st: Mutex::new(JobState {
                        rec: r,
                        listener: None,
                        cancel: None,
                        retry: None,
                        ver: 1,
                    }),
                })
            });
        }
        let inner = Arc::new(Inner {
            reg: Mutex::new(Registry {
                jobs,
                next_id,
                max_conc: cfg.limits.max_jobs.max(1),
                ffmpeg: cfg.ffmpeg.filter(|f| !f.path.as_os_str().is_empty()),
                dirty: false,
                closed: false,
            }),
            vers: Mutex::new(Versions {
                version: 1,
                removed: HashMap::new(),
            }),
            changed: Condvar::new(),
            state_dir: cfg.state_dir,
            limits: cfg.limits,
            closing: CancelToken::new(),
        });
        inner.bump();
        let m = Manager { inner };
        m.start_saver();
        m.schedule();
        let list = m.snapshot();
        Ok((m, list))
    }

    /// The limits in use.
    pub fn limits(&self) -> &Limits {
        &self.inner.limits
    }

    /// Changes the number of simultaneous downloads (at least 1).
    pub fn set_max_concurrent(&self, n: usize) {
        lock(&self.inner.reg).max_conc = n.max(1);
        self.schedule();
    }

    /// Sets the ffmpeg used by the next attempts.
    pub fn set_ffmpeg(&self, ff: Option<Ffmpeg>) {
        lock(&self.inner.reg).ffmpeg = ff.filter(|f| !f.path.as_os_str().is_empty());
    }

    /// Queues a download. `listener` receives its events until
    /// [`detach`](Self::detach) or a terminal event.
    pub fn start(&self, req: Request, meta: Meta, listener: Option<Listener>) -> Result<JobId> {
        if req.url.is_empty() || req.out_path.as_os_str().is_empty() {
            return Err(Error::Invalid("url and outPath are required".into()));
        }
        let id = {
            let mut reg = lock(&self.inner.reg);
            if reg.closed {
                return Err(Error::Canceled(CancelReason::Shutdown));
            }
            reg.next_id += 1;
            let id = reg.next_id;
            let mut st = JobState {
                rec: Record {
                    id,
                    state: State::Queued,
                    req,
                    meta,
                    last: Event {
                        phase: Some(Phase::Queued),
                        total: -1,
                        ..Event::default()
                    },
                    created: now(),
                    updated: now(),
                    ..Record::default()
                },
                listener,
                cancel: None,
                retry: None,
                ver: 0,
            };
            self.inner.changed(&mut st);
            reg.jobs.insert(id, Arc::new(Job { st: Mutex::new(st) }));
            reg.dirty = true;
            id
        };
        self.save();
        self.schedule();
        Ok(id)
    }

    /// [`start`](Self::start) with a bounded channel as the listener
    /// (`limits.event_capacity`). Progress events are dropped while the
    /// channel is full; the receiver ends after the terminal event.
    pub fn start_with_channel(&self, req: Request, meta: Meta) -> Result<(JobId, Receiver<Event>)> {
        let (tx, rx) =
            std::sync::mpsc::sync_channel::<Event>(self.inner.limits.event_capacity.max(4));
        let tx: Mutex<Option<SyncSender<Event>>> = Mutex::new(Some(tx));
        let listener: Listener = Box::new(move |ev: &Event| {
            let mut g = lock(&tx);
            if let Some(s) = g.as_ref() {
                match s.try_send(ev.clone()) {
                    Err(TrySendError::Disconnected(_)) => *g = None,
                    Err(TrySendError::Full(e)) if e.is_terminal() => {
                        // The terminal event must arrive: wait briefly.
                        let _ = s.send(e);
                    }
                    _ => {}
                }
                if ev.is_terminal() {
                    *g = None;
                }
            }
        });
        let id = self.start(req, meta, Some(listener))?;
        Ok((id, rx))
    }

    fn get(&self, id: JobId) -> Option<Arc<Job>> {
        lock(&self.inner.reg).jobs.get(&id).cloned()
    }

    /// Starts queued jobs (oldest first) while slots are free.
    fn schedule(&self) {
        let mut reg = lock(&self.inner.reg);
        if reg.closed {
            return;
        }
        let mut running = 0;
        let mut queued: Vec<(JobId, Arc<Job>)> = Vec::new();
        for (id, j) in &reg.jobs {
            match lock(&j.st).rec.state {
                State::Running => running += 1,
                State::Queued => queued.push((*id, j.clone())),
                _ => {}
            }
        }
        queued.sort_by_key(|(id, _)| *id);
        let ffmpeg = reg.ffmpeg.clone();
        for (id, j) in queued {
            if running >= reg.max_conc {
                break;
            }
            running += 1;
            let cancel = match self.inner.limits.max_job_duration {
                Some(d) => self.inner.closing.child_with_timeout(d),
                None => self.inner.closing.child(),
            };
            let req = {
                let mut st = lock(&j.st);
                st.rec.state = State::Running;
                st.cancel = Some(cancel.clone());
                if let Some(f) = &ffmpeg {
                    st.rec.req.ffmpeg = Some(f.clone());
                }
                st.rec.updated = now();
                st.rec.last.phase = Some(Phase::Downloading);
                self.inner.changed(&mut st);
                st.rec.req.clone()
            };
            reg.dirty = true;
            let m = self.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("dvcore-job-{id}"))
                .spawn(move || m.execute(j, req, cancel));
            if let Err(e) = spawned {
                // Out of threads: the job fails instead of hanging.
                let _ = e;
                running -= 1;
            }
        }
    }

    fn execute(&self, j: Arc<Job>, req: Request, cancel: CancelToken) {
        let limits = &self.inner.limits;
        let emit = |ev: Event| {
            {
                let mut st = lock(&j.st);
                st.deliver(&ev);
                st.rec.last = ev;
                self.inner.changed(&mut st);
            }
            self.inner.set_dirty();
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run::run(&req, limits, req.ffmpeg.as_ref(), &cancel, &emit)
        }))
        .unwrap_or_else(|_| Err(Error::Other("internal error (panic)".into())));
        self.finish(&j, r);
    }

    /// Turns an attempt's outcome into the job state.
    fn finish(&self, j: &Arc<Job>, r: Result<run::Outcome>) {
        {
            let mut st = lock(&j.st);
            st.cancel = None;
            let ev = match r {
                Ok(res) => {
                    st.rec.state = State::Done;
                    st.rec.retries = 0;
                    Event {
                        path: Some(res.path),
                        size: res.size,
                        duration_ms: res.duration_ms,
                        warning: res.warning,
                        percent: 100.0,
                        ..Event::of(EventType::Done)
                    }
                }
                Err(e) => match e.cancel_reason() {
                    Some(CancelReason::Paused) => {
                        st.rec.state = State::Paused;
                        Event {
                            kind: EventType::Paused,
                            speed_bps: 0.0,
                            ..st.rec.last.clone()
                        }
                    }
                    Some(CancelReason::Canceled) => {
                        st.rec.state = State::Canceled;
                        cleanup(&st.rec.req);
                        Event::of(EventType::Canceled)
                    }
                    Some(CancelReason::Shutdown) => {
                        // Interrupted: resumes on the next start.
                        st.rec.state = State::Queued;
                        Event {
                            kind: EventType::Progress,
                            phase: Some(Phase::Queued),
                            speed_bps: 0.0,
                            ..st.rec.last.clone()
                        }
                    }
                    Some(CancelReason::Timeout) => {
                        st.rec.state = State::Error;
                        Event {
                            message: Some("the download took too long and was stopped".into()),
                            ..Event::of(EventType::Error)
                        }
                    }
                    None if e.is_expired() && !st.rec.meta.page_url.is_empty() => {
                        st.rec.state = State::Expired;
                        Event {
                            message: Some("the video link expired; renewing it".into()),
                            ..Event::of(EventType::Expired)
                        }
                    }
                    None if e.is_network() && st.rec.retries < MAX_NETWORK_RETRIES => {
                        st.rec.state = State::Waiting;
                        st.rec.retries += 1;
                        let delay = Duration::from_secs(10 * u64::from(st.rec.retries.min(6)));
                        let timer = self.inner.closing.child();
                        st.retry = Some(timer.clone());
                        let (m, id) = (Arc::downgrade(&self.inner), st.rec.id);
                        let _ = std::thread::Builder::new()
                            .name("dvcore-retry".into())
                            .spawn(move || {
                                if timer.sleep(delay).is_ok()
                                    && let Some(inner) = m.upgrade()
                                {
                                    Manager { inner }.requeue(id, &[State::Waiting]);
                                }
                            });
                        Event {
                            kind: EventType::Waiting,
                            speed_bps: 0.0,
                            message: Some("no connection, retrying".into()),
                            ..st.rec.last.clone()
                        }
                    }
                    None => {
                        st.rec.state = State::Error;
                        Event {
                            message: Some(e.to_string()),
                            ..Event::of(EventType::Error)
                        }
                    }
                },
            };
            st.rec.updated = now();
            st.deliver(&ev);
            st.rec.last = ev;
            self.inner.changed(&mut st);
        }
        self.inner.set_dirty();
        self.save();
        self.schedule();
    }

    /// Moves a job from one of `from` back to the queue.
    fn requeue(&self, id: JobId, from: &[State]) -> bool {
        let Some(j) = self.get(id) else { return false };
        let ok = {
            let mut st = lock(&j.st);
            let ok = from.contains(&st.rec.state);
            if ok {
                st.rec.state = State::Queued;
                st.rec.updated = now();
                st.rec.save_failed = false;
                st.rec.last.kind = EventType::Progress;
                st.rec.last.phase = Some(Phase::Queued);
                st.rec.last.message = None;
                st.stop_retry();
                self.inner.changed(&mut st);
            }
            ok
        };
        if ok {
            self.inner.set_dirty();
            self.save();
            self.schedule();
        }
        ok
    }

    /// Stops a job keeping its partial data. False when it is not running,
    /// queued or waiting.
    pub fn pause(&self, id: JobId) -> bool {
        let Some(j) = self.get(id) else { return false };
        let mut st = lock(&j.st);
        match st.rec.state {
            State::Running => {
                if let Some(c) = &st.cancel {
                    c.cancel(CancelReason::Paused);
                }
                true
            }
            State::Queued | State::Waiting => {
                st.stop_retry();
                st.rec.state = State::Paused;
                st.rec.updated = now();
                st.rec.last.kind = EventType::Paused;
                st.rec.last.speed_bps = 0.0;
                let ev = st.rec.last.clone();
                st.deliver(&ev);
                self.inner.changed(&mut st);
                drop(st);
                self.inner.set_dirty();
                self.save();
                true
            }
            _ => false,
        }
    }

    /// Restarts a paused, failed, waiting or expired job; downloads go on
    /// from their partial data. A job whose save failed goes back to
    /// `done` while its file is still there.
    pub fn resume(&self, id: JobId) -> bool {
        let Some(j) = self.get(id) else { return false };
        {
            let mut st = lock(&j.st);
            st.rec.retries = 0;
            if st.rec.state == State::Error && st.rec.save_failed {
                let path = st.rec.last.path.clone().filter(|p| p.exists());
                if path.is_some() {
                    st.rec.state = State::Done;
                    st.rec.save_failed = false;
                    st.rec.updated = now();
                    st.rec.last.kind = EventType::Done;
                    st.rec.last.message = None;
                    self.inner.changed(&mut st);
                    drop(st);
                    self.inner.set_dirty();
                    self.save();
                    return true;
                }
                // The file is gone: download it again.
            }
        }
        self.requeue(
            id,
            &[State::Paused, State::Error, State::Waiting, State::Expired],
        )
    }

    /// Stops a job and removes its partial data. False when it already
    /// finished.
    pub fn cancel(&self, id: JobId) -> bool {
        let Some(j) = self.get(id) else { return false };
        let mut st = lock(&j.st);
        match st.rec.state {
            State::Running => {
                if let Some(c) = &st.cancel {
                    c.cancel(CancelReason::Canceled);
                }
                true
            }
            State::Queued | State::Paused | State::Waiting | State::Error | State::Expired => {
                st.stop_retry();
                cleanup(&st.rec.req);
                st.rec.state = State::Canceled;
                st.rec.updated = now();
                st.rec.last = Event::of(EventType::Canceled);
                let ev = st.rec.last.clone();
                st.deliver(&ev);
                self.inner.changed(&mut st);
                drop(st);
                self.inner.set_dirty();
                self.save();
                true
            }
            _ => false,
        }
    }

    /// Stops event delivery to the listener; the download goes on. After
    /// it returns the listener is never called again.
    pub fn detach(&self, id: JobId) {
        if let Some(j) = self.get(id) {
            lock(&j.st).listener = None;
        }
    }

    /// Deletes a record (canceling it first). A published file is the
    /// caller's to delete; any other output is removed.
    pub fn remove(&self, id: JobId) {
        self.cancel(id);
        let mut reg = lock(&self.inner.reg);
        if let Some(j) = reg.jobs.remove(&id) {
            let st = lock(&j.st);
            if st.rec.state != State::Saved {
                cleanup(&st.rec.req);
            }
            drop(st);
            reg.dirty = true;
            drop(reg);
            self.inner.forgotten(id);
        } else {
            drop(reg);
        }
        self.save();
    }

    /// Records where the file was published.
    pub fn mark_saved(&self, id: JobId, saved: Saved) {
        if let Some(j) = self.get(id) {
            let mut st = lock(&j.st);
            st.rec.state = State::Saved;
            st.rec.saved = Some(saved);
            st.rec.updated = now();
            st.rec.save_failed = false;
            self.inner.changed(&mut st);
            drop(st);
            self.inner.set_dirty();
            self.save();
        }
    }

    /// Records that publishing a finished download failed: the job shows
    /// as an error, its file is kept, and [`resume`](Self::resume) retries
    /// the save. False unless the job was `done`.
    pub fn mark_save_failed(&self, id: JobId, msg: &str) -> bool {
        let Some(j) = self.get(id) else { return false };
        let mut st = lock(&j.st);
        if st.rec.state != State::Done {
            return false;
        }
        if st.rec.last.path.is_none() {
            st.rec.last.path = Some(st.rec.req.out_path.clone());
        }
        st.rec.state = State::Error;
        st.rec.save_failed = true;
        st.rec.updated = now();
        st.rec.last.kind = EventType::Error;
        st.rec.last.message = Some(format!("Could not save to the gallery: {msg}"));
        self.inner.changed(&mut st);
        drop(st);
        self.inner.set_dirty();
        self.save();
        true
    }

    /// Gives a job new source URLs (after re-extracting an expired link)
    /// and queues it; partial data is reused.
    pub fn replace(
        &self,
        id: JobId,
        url: &str,
        audio_url: Option<&str>,
        headers: Headers,
        chunk_size: u64,
    ) -> bool {
        let Some(j) = self.get(id) else { return false };
        {
            let mut st = lock(&j.st);
            st.rec.req.url = url.to_string();
            st.rec.req.audio_url = audio_url.filter(|s| !s.is_empty()).map(str::to_string);
            st.rec.req.headers = headers;
            if chunk_size > 0 {
                st.rec.req.chunk_size = chunk_size;
            }
            st.rec.retries = 0;
        }
        self.requeue(
            id,
            &[State::Expired, State::Error, State::Paused, State::Waiting],
        )
    }

    /// A job's request.
    pub fn request_of(&self, id: JobId) -> Option<Request> {
        self.get(id).map(|j| lock(&j.st).rec.req.clone())
    }

    /// One job.
    pub fn status(&self, id: JobId) -> Option<Status> {
        self.get(id).map(|j| lock(&j.st).status())
    }

    /// Every job, newest first.
    pub fn snapshot(&self) -> Vec<Status> {
        let list: Vec<Arc<Job>> = lock(&self.inner.reg).jobs.values().cloned().collect();
        let mut out: Vec<Status> = list.iter().map(|j| lock(&j.st).status()).collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.id));
        out
    }

    /// The changes after version `since`, waiting up to `timeout` for one
    /// when there is none. `since` 0 (or a version this manager never
    /// issued) returns the full list.
    pub fn await_changes(&self, since: i64, timeout: Duration) -> Changes {
        let deadline = Instant::now() + timeout;
        let mut v = lock(&self.inner.vers);
        loop {
            let cur = v.version;
            if since <= 0 || since > cur {
                drop(v);
                return Changes {
                    version: cur,
                    full: true,
                    jobs: self.snapshot(),
                    removed: Vec::new(),
                };
            }
            if cur > since {
                drop(v);
                return self.changes_since(since);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Changes {
                    version: cur,
                    ..Changes::default()
                };
            }
            v = self
                .inner
                .changed
                .wait_timeout(v, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    fn changes_since(&self, since: i64) -> Changes {
        let (cur, gone, too_old) = {
            let v = lock(&self.inner.vers);
            let min_removed = v.removed.values().copied().min().unwrap_or(v.version);
            let gone: Vec<JobId> = v
                .removed
                .iter()
                .filter(|(_, rv)| **rv > since)
                .map(|(id, _)| *id)
                .collect();
            (
                v.version,
                gone,
                v.removed.len() >= REMOVED_LIMIT / 2 && since < min_removed,
            )
        };
        if too_old {
            return Changes {
                version: cur,
                full: true,
                jobs: self.snapshot(),
                removed: Vec::new(),
            };
        }
        let list: Vec<Arc<Job>> = lock(&self.inner.reg).jobs.values().cloned().collect();
        let mut jobs: Vec<Status> = list
            .iter()
            .filter_map(|j| {
                let st = lock(&j.st);
                (st.ver > since).then(|| st.status())
            })
            .collect();
        jobs.sort_by_key(|s| std::cmp::Reverse(s.id));
        Changes {
            version: cur,
            full: false,
            jobs,
            removed: gone,
        }
    }

    /// Removes finished jobs (done, error, canceled, expired) and their
    /// files once older than `limits.file_ttl` (servers). Returns how many
    /// were removed. Runs every few seconds on its own when a TTL is set.
    pub fn sweep(&self) -> usize {
        let Some(ttl) = self.inner.limits.file_ttl else {
            return 0;
        };
        let cutoff = now() - ttl.as_millis() as i64;
        let old: Vec<JobId> = lock(&self.inner.reg)
            .jobs
            .iter()
            .filter(|(_, j)| {
                let st = lock(&j.st);
                matches!(
                    st.rec.state,
                    State::Done | State::Error | State::Canceled | State::Expired
                ) && st.rec.updated < cutoff
            })
            .map(|(id, _)| *id)
            .collect();
        for id in &old {
            // Done files are the caller's until the TTL; then they go too.
            if let Some(j) = self.get(*id) {
                let st = lock(&j.st);
                if st.rec.state == State::Done {
                    let _ = fs::remove_file(&st.rec.req.out_path);
                }
            }
            self.remove(*id);
        }
        old.len()
    }

    /// Stops every running job (they resume on the next start, as
    /// `queued`), writes `jobs.json`, and refuses new jobs.
    pub fn shutdown(&self) {
        {
            let mut reg = lock(&self.inner.reg);
            reg.closed = true;
        }
        self.inner.closing.cancel(CancelReason::Shutdown);
        // Wait (bounded) for running jobs to record their state.
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until && self.snapshot().iter().any(|s| s.state == State::Running) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.inner.set_dirty();
        self.save();
    }

    // ---- persistence

    /// Writes `jobs.json` atomically when something changed, trimming old
    /// history.
    fn save(&self) {
        let Some(dir) = &self.inner.state_dir else {
            return;
        };
        let mut recs: Vec<Record> = {
            let mut reg = lock(&self.inner.reg);
            if !reg.dirty {
                return;
            }
            reg.dirty = false;
            reg.jobs.values().map(|j| lock(&j.st).rec.clone()).collect()
        };
        recs.sort_by_key(|r| std::cmp::Reverse(r.id));
        let mut finished = 0;
        let mut dropped = Vec::new();
        recs.retain(|r| {
            if matches!(r.state, State::Saved | State::Canceled) {
                finished += 1;
                if finished > HISTORY_LIMIT {
                    dropped.push(r.id);
                    return false;
                }
            }
            true
        });
        if !dropped.is_empty() {
            let mut reg = lock(&self.inner.reg);
            for id in &dropped {
                reg.jobs.remove(id);
            }
            drop(reg);
            for id in dropped {
                self.inner.forgotten(id);
            }
        }
        let write = || -> std::io::Result<()> {
            let b = serde_json::to_vec(&recs).map_err(std::io::Error::other)?;
            let tmp = dir.join("jobs.json.tmp");
            fs::write(&tmp, b)?;
            fs::rename(&tmp, dir.join("jobs.json"))
        };
        if write().is_err() {
            // Try again at the next save.
            self.inner.set_dirty();
        }
    }

    /// Flushes progress every 3 s and runs the TTL sweep.
    fn start_saver(&self) {
        if self.inner.state_dir.is_none() && self.inner.limits.file_ttl.is_none() {
            return;
        }
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        let closing = self.inner.closing.clone();
        let _ = std::thread::Builder::new()
            .name("dvcore-jobs-saver".into())
            .spawn(move || {
                while closing.sleep(Duration::from_secs(3)).is_ok() {
                    let Some(inner) = weak.upgrade() else { return };
                    let m = Manager { inner };
                    m.save();
                    m.sweep();
                }
            });
    }
}

/// Removes a job's partial data: output, resume state and temp dir.
fn cleanup(req: &Request) {
    if req.out_path.as_os_str().is_empty() {
        return;
    }
    let _ = fs::remove_file(&req.out_path);
    let _ = fs::remove_file(run::suffixed(&req.out_path, ".dvstate"));
    let tmp = req
        .tmp_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| run::suffixed(&req.out_path, ".parts"));
    let _ = fs::remove_dir_all(tmp);
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn f<T: Send + Sync>() {}
    f::<Manager>();
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
