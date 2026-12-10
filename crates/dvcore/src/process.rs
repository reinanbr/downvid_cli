//! Child processes (yt-dlp, ffmpeg) bound to a [`CancelToken`].
//!
//! The process is killed as soon as the token fires (checked every 50 ms),
//! and its output is captured with caps, so a
//! runaway tool cannot fill memory.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use crate::cancel::CancelToken;
use crate::error::{Error, Result};

/// Most stderr kept (its tail), in bytes.
const STDERR_CAP: usize = 256 << 10;

/// What a finished process left.
#[derive(Debug, Clone, Default)]
pub struct Output {
    /// Captured standard output (empty when lines were streamed).
    pub stdout: Vec<u8>,
    /// The tail of standard error.
    pub stderr: String,
    /// The exit code; `None` when killed by a signal.
    pub code: Option<i32>,
    /// Wall time.
    pub elapsed: Duration,
}

impl Output {
    /// Exited with code 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs `cmd` to completion, capturing at most `stdout_cap` bytes of
/// standard output. Canceling `cancel` kills the process and returns
/// [`Error::Canceled`].
pub fn run(cmd: &mut Command, cancel: &CancelToken, stdout_cap: usize) -> Result<Output> {
    run_inner(cmd, cancel, stdout_cap, None, None)
}

/// Writes standard input of a child (runs on its own thread).
pub type Feed = Box<dyn FnOnce(&mut ChildStdin) -> std::io::Result<()> + Send>;

/// [`run`] with `feed` writing the child's standard input (ffmpeg reading
/// `pipe:0`). A feed error is reported when the process itself succeeded.
pub fn run_feed(cmd: &mut Command, cancel: &CancelToken, feed: Feed) -> Result<Output> {
    run_inner(cmd, cancel, 1 << 20, None, Some(feed))
}

/// Runs `cmd`, handing every line of standard output to `on_line` (ffmpeg's
/// `-progress pipe:1`). Standard output is not kept.
pub fn run_lines(
    cmd: &mut Command,
    cancel: &CancelToken,
    on_line: &mut dyn FnMut(&str),
) -> Result<Output> {
    run_inner(cmd, cancel, 0, Some(on_line), None)
}

fn spawn(cmd: &mut Command, piped_stdin: bool) -> Result<Child> {
    cmd.stdin(if piped_stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .map_err(|e| {
        Error::Other(format!(
            "could not run {}: {e}",
            cmd.get_program().to_string_lossy()
        ))
    })
}

fn run_inner(
    cmd: &mut Command,
    cancel: &CancelToken,
    stdout_cap: usize,
    mut on_line: Option<&mut dyn FnMut(&str)>,
    feed: Option<Feed>,
) -> Result<Output> {
    cancel.check()?;
    let t0 = Instant::now();
    let mut child = spawn(cmd, feed.is_some())?;
    let feeder = match (feed, child.stdin.take()) {
        (Some(f), Some(mut stdin)) => Some(std::thread::spawn(move || {
            let r = f(&mut stdin);
            drop(stdin); // EOF for the child
            r
        })),
        _ => None,
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let name = cmd.get_program().to_string_lossy().into_owned();

    let err_reader = stderr.map(|mut e| {
        std::thread::spawn(move || {
            let mut keep: Vec<u8> = Vec::new();
            let mut buf = [0u8; 8192];
            while let Ok(n) = e.read(&mut buf) {
                if n == 0 {
                    break;
                }
                keep.extend_from_slice(&buf[..n]);
                if keep.len() > 2 * STDERR_CAP {
                    keep.drain(..keep.len() - STDERR_CAP);
                }
            }
            if keep.len() > STDERR_CAP {
                keep.drain(..keep.len() - STDERR_CAP);
            }
            String::from_utf8_lossy(&keep).into_owned()
        })
    });
    // Lines travel over a bounded channel; captured output comes back
    // from the reader thread.
    let (tx, rx) = sync_channel::<String>(64);
    let line_mode = on_line.is_some();
    let out_reader = stdout.map(|so| {
        std::thread::spawn(move || -> (Vec<u8>, bool) {
            if line_mode {
                let mut r = BufReader::new(so);
                let mut line = String::new();
                while r.read_line(&mut line).unwrap_or(0) > 0 {
                    if tx.send(line.trim_end().to_string()).is_err() {
                        break;
                    }
                    line.clear();
                }
                return (Vec::new(), false);
            }
            drop(tx);
            let mut r = so;
            let mut out = Vec::new();
            let mut overflow = false;
            let mut buf = [0u8; 64 << 10];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if out.len() + n > stdout_cap {
                    // Keep reading so the child does not block on a full
                    // pipe; the output is refused below.
                    overflow = true;
                    continue;
                }
                out.extend_from_slice(&buf[..n]);
            }
            (out, overflow)
        })
    });

    let status = loop {
        if let Some(f) = on_line.as_mut() {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(l) => {
                    f(&l);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(r) = cancel.reason() {
            // The readers are left to finish on their own: a grandchild
            // may still hold the pipes.
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Canceled(r));
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => return Err(e.into()),
        }
    };
    if let Some(f) = on_line.as_mut() {
        while let Ok(l) = rx.recv() {
            f(&l);
        }
    }
    let (stdout, overflow) = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let feed_err = feeder.and_then(|h| h.join().ok()).and_then(|r| r.err());
    if status.success()
        && let Some(e) = feed_err
    {
        return Err(Error::Other(format!("{name} input: {e}")));
    }
    if overflow {
        return Err(Error::Other(format!(
            "{name} printed more than {stdout_cap} bytes"
        )));
    }
    Ok(Output {
        stdout,
        stderr,
        code: status.code(),
        elapsed: t0.elapsed(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::error::CancelReason;

    #[test]
    fn captures_output_and_exit_code() {
        let o = run(
            Command::new("sh").args(["-c", "echo hi; echo oops >&2; exit 3"]),
            &CancelToken::new(),
            1 << 20,
        )
        .unwrap();
        assert_eq!(o.stdout, b"hi\n");
        assert_eq!(o.stderr.trim(), "oops");
        assert_eq!(o.code, Some(3));
    }

    #[test]
    fn cancel_kills_the_child() {
        let t = CancelToken::new();
        let t2 = t.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            t2.cancel(CancelReason::Canceled);
        });
        let t0 = Instant::now();
        let r = run(Command::new("sleep").arg("30"), &t, 1024);
        assert!(matches!(r, Err(Error::Canceled(CancelReason::Canceled))));
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn feed_writes_stdin() {
        let o = run_feed(
            Command::new("wc").arg("-c"),
            &CancelToken::new(),
            Box::new(|w| std::io::Write::write_all(w, &[7u8; 1000])),
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "1000");
    }

    #[test]
    fn lines_are_streamed() {
        let mut got = Vec::new();
        run_lines(
            Command::new("sh").args(["-c", "printf 'a=1\\nb=2\\n'"]),
            &CancelToken::new(),
            &mut |l| got.push(l.to_string()),
        )
        .unwrap();
        assert_eq!(got, ["a=1", "b=2"]);
    }
}
