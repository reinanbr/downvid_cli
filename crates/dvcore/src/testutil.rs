//! A small HTTP/1.1 test server: ranges, per-response rate limits, stalls,
//! custom statuses. Only for unit tests (no network needed).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// A parsed request.
#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    #[allow(dead_code)]
    pub path: String,
    pub headers: HashMap<String, String>,
}

impl Req {
    pub fn header(&self, k: &str) -> &str {
        self.headers
            .get(&k.to_ascii_lowercase())
            .map_or("", |s| s.as_str())
    }
}

/// What the handler answers.
pub enum Reply {
    /// A body served with Range support (206 for `Range:` requests).
    Ranged {
        body: Arc<Vec<u8>>,
        content_type: &'static str,
        /// Bytes per second; 0 = unlimited.
        rate: usize,
    },
    /// A body served whole, ignoring Range.
    Plain {
        body: Arc<Vec<u8>>,
        content_type: &'static str,
    },
    /// A status with an empty body.
    Status(u16),
    /// 206 headers for the whole file, `n` bytes, then silence for `hold`.
    Stall {
        body: Arc<Vec<u8>>,
        n: usize,
        hold: Duration,
    },
}

type Handler = dyn Fn(&Req) -> Reply + Send + Sync;

/// A running server; stops when dropped.
pub struct Server {
    pub url: String,
    pub connections: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
    }
}

pub fn serve(h: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let connections = Arc::new(AtomicU32::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let h: Arc<Handler> = Arc::new(h);
    {
        let (connections, stop) = (connections.clone(), stop.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(s) = s else { continue };
                connections.fetch_add(1, Ordering::Relaxed);
                let h = h.clone();
                std::thread::spawn(move || {
                    let _ = conn(s, &*h);
                });
            }
        });
    }
    Server {
        url,
        connections,
        stop,
    }
}

fn conn(s: TcpStream, h: &Handler) -> std::io::Result<()> {
    let mut r = BufReader::new(s.try_clone()?);
    let mut w = s;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("/").to_string();
        let mut headers = HashMap::new();
        loop {
            let mut l = String::new();
            r.read_line(&mut l)?;
            let l = l.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        if let Some(n) = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
        {
            let mut b = vec![0; n];
            r.read_exact(&mut b)?;
        }
        let req = Req {
            method,
            path,
            headers,
        };
        respond(&mut w, &req, h(&req))?;
    }
}

fn parse_range(v: &str, len: usize) -> Option<(usize, usize)> {
    let v = v.strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;
    let a: usize = a.parse().ok()?;
    let b: usize = if b.is_empty() {
        len - 1
    } else {
        b.parse().ok()?
    };
    (a < len).then_some((a, b.min(len - 1)))
}

fn respond(w: &mut TcpStream, req: &Req, reply: Reply) -> std::io::Result<()> {
    match reply {
        Reply::Status(code) => write!(w, "HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n"),
        Reply::Plain { body, content_type } => {
            write!(
                w,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )?;
            if req.method != "HEAD" {
                w.write_all(&body)?;
            }
            Ok(())
        }
        Reply::Stall { body, n, hold } => {
            write!(
                w,
                "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\n\r\n",
                body.len() - 1,
                body.len(),
                body.len()
            )?;
            w.write_all(&body[..n])?;
            w.flush()?;
            std::thread::sleep(hold);
            Err(std::io::ErrorKind::ConnectionAborted.into())
        }
        Reply::Ranged {
            body,
            content_type,
            rate,
        } => {
            let len = body.len();
            let (status, a, b) = match parse_range(req.header("range"), len) {
                Some((a, b)) => (206, a, b),
                None if !req.header("range").is_empty() => {
                    return write!(w, "HTTP/1.1 416 Range\r\nContent-Length: 0\r\n\r\n");
                }
                None => (200, 0, len - 1),
            };
            let mut head = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n",
                b - a + 1
            );
            if status == 206 {
                head += &format!("Content-Range: bytes {a}-{b}/{len}\r\n");
            }
            head += "\r\n";
            w.write_all(head.as_bytes())?;
            if req.method == "HEAD" {
                return Ok(());
            }
            let data = &body[a..=b];
            if rate == 0 {
                return w.write_all(data);
            }
            const STEP: usize = 16 << 10;
            for c in data.chunks(STEP) {
                w.write_all(c)?;
                w.flush()?;
                std::thread::sleep(Duration::from_secs_f64(c.len() as f64 / rate as f64));
            }
            Ok(())
        }
    }
}

/// Pseudo-random bytes (xorshift), so tests need no rand crate.
pub fn random_data(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ n as u64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A fresh temp folder for one test.
pub fn temp_dir(name: &str) -> std::path::PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    static SWEEP: std::sync::Once = std::sync::Once::new();
    // Folders of finished test runs (their process is gone) are removed.
    SWEEP.call_once(|| {
        let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
            return;
        };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let Some(rest) = n.strip_prefix("dvcore-test-") else {
                continue;
            };
            let pid = rest.rsplit('-').nth(1).and_then(|p| p.parse::<u32>().ok());
            if let Some(pid) = pid
                && pid != std::process::id()
                && cfg!(target_os = "linux")
                && !std::path::Path::new(&format!("/proc/{pid}")).exists()
            {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    });
    let d = std::env::temp_dir().join(format!(
        "dvcore-test-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}
