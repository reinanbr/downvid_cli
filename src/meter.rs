//! Mirrors dvcore's lock-free [`Progress`] counters into indicatif bars.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dvcore::{Phase, Progress};
use indicatif::ProgressBar;

/// What a bar shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Bytes over the total size.
    Bytes,
    /// HLS segments done over the segment count.
    Segments,
}

/// Runs `f` with a fresh [`Progress`] while a thread copies it into `pb`
/// every 100 ms. `on_phase` is called (from that thread) when the phase
/// changes, e.g. to swap the bar for a "muxing" spinner.
pub fn track<T>(
    pb: &ProgressBar,
    unit: Unit,
    on_phase: &(dyn Fn(Phase) + Sync),
    f: impl FnOnce(&Progress) -> T,
) -> T {
    let progress = Progress::new();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut phase = progress.phase();
            loop {
                let stop = done.load(Ordering::Acquire);
                sync(pb, unit, &progress);
                let p = progress.phase();
                if p != phase {
                    phase = p;
                    on_phase(p);
                }
                if stop {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let r = f(&progress);
        done.store(true, Ordering::Release);
        r
    })
}

fn sync(pb: &ProgressBar, unit: Unit, p: &Progress) {
    let s = p.snapshot();
    match unit {
        Unit::Bytes => {
            if let Some(t) = s.total {
                pb.set_length(t);
            }
            pb.set_position(s.bytes);
        }
        Unit::Segments => {
            pb.set_length(u64::from(s.segments_total));
            pb.set_position(u64::from(s.segments_done));
        }
    }
}
