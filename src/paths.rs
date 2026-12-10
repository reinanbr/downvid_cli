//! Where the CLI saves videos and keeps unfinished downloads.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Videos go to ~/Videos/DownVid (the XDG videos folder when configured).
pub fn video_dir() -> PathBuf {
    // Without XDG user dirs configured, the conventional ~/Videos.
    dirs::video_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DownVid")
}

/// The cache folder holding unfinished downloads.
pub fn parts_root() -> PathBuf {
    crate::tools::cache_dir().join("parts")
}

/// The folder holding a download's intermediate files (see
/// [`dvcore::names::parts_dir`]).
pub fn parts_dir(out: &Path) -> PathBuf {
    dvcore::names::parts_dir(&parts_root(), out)
}

/// Partial downloads not touched for this long are deleted.
const STALE_PARTS: Duration = Duration::from_secs(7 * 24 * 3600);

/// Deletes the intermediate files of downloads abandoned for over a week,
/// so the cache does not grow out of sight.
pub fn prune_parts() {
    dvcore::names::prune_dirs(&parts_root(), STALE_PARTS);
}
