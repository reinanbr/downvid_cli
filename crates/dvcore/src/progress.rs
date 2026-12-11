//! Lock-free progress counters shared by the workers of one download.
//!
//! Workers add bytes and segments with relaxed atomics (no allocation, no
//! lock on the hot path); a consumer samples them on its own clock (the job
//! manager every 500 ms, the CLI's progress bar) with [`Progress::snapshot`].

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// What a download is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Waiting for a free slot.
    Queued,
    /// Fetching bytes.
    #[default]
    Downloading,
    /// Joining streams into the output container.
    Muxing,
    /// Encoding/tagging audio (ffmpeg).
    Converting,
}

impl Phase {
    /// The wire name (`"downloading"`...).
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Downloading => "downloading",
            Phase::Muxing => "muxing",
            Phase::Converting => "converting",
        }
    }

    fn from_u8(v: u8) -> Phase {
        match v {
            0 => Phase::Queued,
            2 => Phase::Muxing,
            3 => Phase::Converting,
            _ => Phase::Downloading,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Phase::Queued => 0,
            Phase::Downloading => 1,
            Phase::Muxing => 2,
            Phase::Converting => 3,
        }
    }
}

/// Progress of one download, updated by its workers.
#[derive(Debug)]
pub struct Progress {
    bytes: AtomicU64,
    total: AtomicI64,
    estimate: AtomicBool,
    seg_done: AtomicU32,
    seg_total: AtomicU32,
    phase: AtomicU8,
    convert: AtomicU32,
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

/// A sample of [`Progress`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ProgressSnapshot {
    /// Bytes received so far.
    pub bytes: u64,
    /// Expected size; `None` while unknown.
    pub total: Option<u64>,
    /// `total` is an estimate (HLS: bandwidth x duration).
    pub total_estimate: bool,
    /// HLS segments finished.
    pub segments_done: u32,
    /// HLS segments in the playlist(s); 0 for plain files.
    pub segments_total: u32,
    /// Current phase.
    pub phase: Phase,
    /// 0..=100: conversion progress in the converting phase, segments when
    /// known, else bytes over total.
    pub percent: f64,
}

impl Progress {
    /// Zeroed counters, phase "downloading", total unknown.
    pub fn new() -> Self {
        Progress {
            bytes: AtomicU64::new(0),
            total: AtomicI64::new(-1),
            estimate: AtomicBool::new(false),
            seg_done: AtomicU32::new(0),
            seg_total: AtomicU32::new(0),
            phase: AtomicU8::new(Phase::Downloading.to_u8()),
            convert: AtomicU32::new(0),
        }
    }

    /// Adds received bytes.
    pub fn add_bytes(&self, n: u64) {
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }

    /// Takes back bytes counted by an attempt that restarts from zero.
    pub fn sub_bytes(&self, n: u64) {
        let mut old = self.bytes.load(Ordering::Relaxed);
        loop {
            match self.bytes.compare_exchange_weak(
                old,
                old.saturating_sub(n),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => old = current,
            }
        }
    }

    /// Replaces the byte count (a restarted stream, HLS totals).
    pub fn set_bytes(&self, n: u64) {
        self.bytes.store(n, Ordering::Relaxed);
    }

    /// Bytes received so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Sets the expected size (exact).
    pub fn set_total(&self, n: u64) {
        self.total.store(n as i64, Ordering::Relaxed);
    }

    /// Sets an estimated size (HLS).
    pub fn set_total_estimate(&self, n: u64) {
        self.estimate.store(true, Ordering::Relaxed);
        self.total.store(n as i64, Ordering::Relaxed);
    }

    /// Expected size, when known.
    pub fn total(&self) -> Option<u64> {
        let t = self.total.load(Ordering::Relaxed);
        (t >= 0).then_some(t as u64)
    }

    /// Sets the segment counters (HLS).
    pub fn set_segments(&self, done: u32, total: u32) {
        self.seg_total.store(total, Ordering::Relaxed);
        self.seg_done.store(done, Ordering::Relaxed);
    }

    /// One more segment finished.
    pub fn segment_done(&self) {
        self.seg_done.fetch_add(1, Ordering::Relaxed);
    }

    /// Moves to another phase.
    pub fn set_phase(&self, p: Phase) {
        self.phase.store(p.to_u8(), Ordering::Relaxed);
    }

    /// The current phase.
    pub fn phase(&self) -> Phase {
        Phase::from_u8(self.phase.load(Ordering::Relaxed))
    }

    /// Conversion progress, 0.0..=1.0 (ffmpeg's position over the duration).
    pub fn set_convert(&self, f: f64) {
        self.convert
            .store((f.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
    }

    /// The current values.
    pub fn snapshot(&self) -> ProgressSnapshot {
        let bytes = self.bytes();
        let total = self.total();
        let segments_done = self.seg_done.load(Ordering::Relaxed);
        let segments_total = self.seg_total.load(Ordering::Relaxed);
        let phase = self.phase();
        let percent = if phase == Phase::Converting {
            f64::from(self.convert.load(Ordering::Relaxed)) / 10.0
        } else if segments_total > 0 {
            100.0 * f64::from(segments_done) / f64::from(segments_total)
        } else {
            match total {
                Some(t) if t > 0 => (100.0 * bytes as f64 / t as f64).min(100.0),
                _ => 0.0,
            }
        };
        ProgressSnapshot {
            bytes,
            total,
            total_estimate: self.estimate.load(Ordering::Relaxed),
            segments_done,
            segments_total,
            phase,
            percent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_prefers_conversion_then_segments_then_bytes() {
        let p = Progress::new();
        assert_eq!(p.snapshot().total, None);
        p.set_total(200);
        p.add_bytes(50);
        assert_eq!(p.snapshot().percent, 25.0);
        p.set_segments(1, 4);
        p.add_bytes(10);
        assert_eq!(p.snapshot().percent, 25.0);
        p.segment_done();
        assert_eq!(p.snapshot().percent, 50.0);
        p.set_phase(Phase::Converting);
        p.set_convert(0.42);
        assert_eq!(p.snapshot().percent, 42.0);
        assert_eq!(p.snapshot().bytes, 60);
    }
}
