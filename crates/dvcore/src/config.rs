//! Resource limits: one struct for every knob that bounds memory, CPU,
//! connections and disk.
//!
//! Every value has a sensible default; [`Limits::server`] suits a 2 CPU /
//! 6 GB container and [`Limits::phone`] a phone. Memory per download is
//! roughly `connections x write_buffer` (each connection coalesces its
//! socket reads in one fixed buffer) plus the HLS segments in flight
//! (`connections` segments at most, written to disk as they arrive).

use std::path::PathBuf;
use std::time::Duration;

/// The most parallel connections one download may use.
pub const MAX_CONNECTIONS: usize = 16;

/// Bounds for every dvcore operation.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// Jobs running at the same time in a [`jobs::Manager`](crate::jobs::Manager);
    /// the others wait in the queue.
    pub max_jobs: usize,
    /// Parallel connections of one download (file ranges, HLS segments),
    /// 1..=[`MAX_CONNECTIONS`].
    pub connections: usize,
    /// Bytes each connection buffers before writing to disk.
    pub write_buffer: usize,
    /// Refuse (and stop) downloads larger than this; `None` = no limit.
    pub max_file_size: Option<u64>,
    /// Refuse media longer than this (seconds known before downloading);
    /// `None` = no limit.
    pub max_media_duration: Option<Duration>,
    /// Stop a job that runs longer than this; `None` = no limit.
    pub max_job_duration: Option<Duration>,
    /// Where intermediate files go; `None` = next to the output
    /// (`<out>.parts`), as the Go cores did.
    pub temp_dir: Option<PathBuf>,
    /// Finished jobs (and their files) are removed by
    /// [`jobs::Manager::sweep`](crate::jobs::Manager::sweep) after this;
    /// `None` keeps them.
    pub file_ttl: Option<Duration>,
    /// A response that delivers nothing for this long is dropped and
    /// retried.
    pub stall_timeout: Duration,
    /// Consecutive failures of one range or segment before giving up.
    pub retries: u32,
    /// Simultaneous yt-dlp processes (each one is a Python VM).
    pub max_extractions: usize,
    /// One yt-dlp run is killed after this.
    pub extract_timeout: Duration,
    /// Largest HLS segment accepted in memory (segments are fetched whole,
    /// decrypted, then written).
    pub max_segment_size: u64,
    /// Capacity of bounded event channels (job events): slow consumers
    /// lose intermediate progress events, never terminal ones.
    pub event_capacity: usize,
}

impl Default for Limits {
    /// A desktop: 2 jobs, 8 connections, 512 KiB per connection.
    fn default() -> Self {
        Limits {
            max_jobs: 2,
            connections: 8,
            write_buffer: 512 << 10,
            max_file_size: None,
            max_media_duration: None,
            max_job_duration: None,
            temp_dir: None,
            file_ttl: None,
            stall_timeout: Duration::from_secs(30),
            retries: 4,
            max_extractions: 4,
            extract_timeout: Duration::from_secs(90),
            max_segment_size: 256 << 20,
            event_capacity: 256,
        }
    }
}

impl Limits {
    /// A shared server with 2 CPUs and 6 GB: 3 jobs, 1 GiB files, 2 h media,
    /// 30 min file TTL, 6 yt-dlp processes (the Go web backend's defaults).
    pub fn server() -> Self {
        Limits {
            max_jobs: 3,
            connections: 8,
            write_buffer: 256 << 10,
            max_file_size: Some(1 << 30),
            max_media_duration: Some(Duration::from_secs(2 * 3600)),
            max_job_duration: Some(Duration::from_secs(2 * 3600)),
            file_ttl: Some(Duration::from_secs(30 * 60)),
            max_extractions: 6,
            max_segment_size: 64 << 20,
            ..Limits::default()
        }
    }

    /// A phone: 2 jobs, 8 connections, 256 KiB per connection, 2 yt-dlp
    /// runs at most.
    pub fn phone() -> Self {
        Limits {
            max_jobs: 2,
            connections: 8,
            write_buffer: 256 << 10,
            max_extractions: 2,
            max_segment_size: 64 << 20,
            ..Limits::default()
        }
    }

    /// `connections` clamped to 1..=[`MAX_CONNECTIONS`].
    pub fn clamped_connections(&self) -> usize {
        clamp_connections(self.connections)
    }
}

/// Clamps a connection count to 1..=[`MAX_CONNECTIONS`].
pub fn clamp_connections(n: usize) -> usize {
    n.clamp(1, MAX_CONNECTIONS)
}
