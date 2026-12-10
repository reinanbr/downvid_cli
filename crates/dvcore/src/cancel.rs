//! Cooperative cancellation.
//!
//! A [`CancelToken`] is checked in every download loop (between socket
//! reads, between segments, between muxed samples) and passed to child
//! processes, which are killed when it fires (see [`crate::process`]).
//! Tokens form a tree: canceling a parent cancels its children, so a job
//! token stops every connection and process of that job.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::{CancelReason, Error, Result};

const LIVE: u8 = 0;

fn encode(r: CancelReason) -> u8 {
    match r {
        CancelReason::Canceled => 1,
        CancelReason::Paused => 2,
        CancelReason::Timeout => 3,
        CancelReason::Shutdown => 4,
    }
}

fn decode(v: u8) -> Option<CancelReason> {
    Some(match v {
        1 => CancelReason::Canceled,
        2 => CancelReason::Paused,
        3 => CancelReason::Timeout,
        4 => CancelReason::Shutdown,
        _ => return None,
    })
}

#[derive(Debug)]
struct Inner {
    state: AtomicU8,
    deadline: Option<Instant>,
    parent: Option<Arc<Inner>>,
    // Wakes sleepers when this token is canceled.
    lock: Mutex<()>,
    cv: Condvar,
}

impl Inner {
    fn reason(&self) -> Option<CancelReason> {
        if let Some(r) = decode(self.state.load(Ordering::Acquire)) {
            return Some(r);
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Some(CancelReason::Timeout);
        }
        self.parent.as_ref().and_then(|p| p.reason())
    }
}

/// A cheap, cloneable cancellation flag shared between threads.
///
/// ```
/// use dvcore::{CancelToken, CancelReason};
/// let job = CancelToken::new();
/// let conn = job.child();
/// job.cancel(CancelReason::Paused);
/// assert_eq!(conn.reason(), Some(CancelReason::Paused));
/// assert!(conn.check().is_err());
/// ```
#[derive(Debug, Clone)]
pub struct CancelToken(Arc<Inner>);

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// A live token with no deadline.
    pub fn new() -> Self {
        Self::build(None, None)
    }

    /// A token that never fires unless canceled (alias of [`new`](Self::new),
    /// for call sites that do not cancel).
    pub fn none() -> Self {
        Self::new()
    }

    fn build(parent: Option<Arc<Inner>>, deadline: Option<Instant>) -> Self {
        CancelToken(Arc::new(Inner {
            state: AtomicU8::new(LIVE),
            deadline,
            parent,
            lock: Mutex::new(()),
            cv: Condvar::new(),
        }))
    }

    /// A token canceled with this one (and also on its own).
    pub fn child(&self) -> Self {
        Self::build(Some(self.0.clone()), None)
    }

    /// A child that also fires with [`CancelReason::Timeout`] after `d`.
    pub fn child_with_timeout(&self, d: Duration) -> Self {
        Self::build(Some(self.0.clone()), Some(Instant::now() + d))
    }

    /// Cancels the token (and its children). The first reason wins.
    pub fn cancel(&self, reason: CancelReason) {
        let _ = self.0.state.compare_exchange(
            LIVE,
            encode(reason),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _g = self.0.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.0.cv.notify_all();
    }

    /// Why the token fired, or `None` while it is live.
    pub fn reason(&self) -> Option<CancelReason> {
        self.0.reason()
    }

    /// True once canceled (here, by a parent or by a deadline).
    pub fn is_canceled(&self) -> bool {
        self.reason().is_some()
    }

    /// `Err(Error::Canceled)` once canceled: the check for loops.
    pub fn check(&self) -> Result<()> {
        match self.reason() {
            Some(r) => Err(Error::Canceled(r)),
            None => Ok(()),
        }
    }

    /// Sleeps for `d`, waking early (with an error) when canceled. A parent
    /// cancel is noticed within 100 ms.
    pub fn sleep(&self, d: Duration) -> Result<()> {
        let end = Instant::now() + d;
        let mut g = self.0.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            self.check()?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            let step = (end - now).min(Duration::from_millis(100));
            g = self
                .0
                .cv
                .wait_timeout(g, step)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_cancels_children_first_reason_wins() {
        let p = CancelToken::new();
        let c = p.child();
        let gc = c.child();
        assert!(!gc.is_canceled());
        c.cancel(CancelReason::Paused);
        assert_eq!(gc.reason(), Some(CancelReason::Paused));
        assert!(!p.is_canceled());
        p.cancel(CancelReason::Canceled);
        p.cancel(CancelReason::Shutdown);
        assert_eq!(p.reason(), Some(CancelReason::Canceled));
        // The child keeps its own (earlier) reason.
        assert_eq!(c.reason(), Some(CancelReason::Paused));
    }

    #[test]
    fn sleep_wakes_on_cancel_and_deadline() {
        let t = CancelToken::new();
        let t2 = t.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            t2.cancel(CancelReason::Canceled);
        });
        let t0 = Instant::now();
        assert!(t.sleep(Duration::from_secs(10)).is_err());
        assert!(t0.elapsed() < Duration::from_secs(2));
        h.join().unwrap();

        let d = CancelToken::new().child_with_timeout(Duration::from_millis(30));
        assert!(d.sleep(Duration::from_secs(5)).is_err());
        assert_eq!(d.reason(), Some(CancelReason::Timeout));
    }
}
