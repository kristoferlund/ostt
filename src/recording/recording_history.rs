//! Recording history management for retry and replay functionality.
//!
//! Manages audio recording files stored in the recordings directory.
//! Files are named with timestamps for automatic chronological sorting.

use anyhow::Result;
use std::fs;
use std::path::PathBuf;

/// Maximum number of saved recordings retained in the recordings directory.
const MAX_RECORDINGS: usize = 10;

/// Cleans up old recordings to keep only the 10 most recent.
pub fn prune_old_recordings() {
    let recordings = match list_recording_files() {
        Ok(recordings) => recordings,
        Err(err) => {
            tracing::warn!("Failed to list recordings for cleanup: {}", err);
            return;
        }
    };

    prune_excess_files(&recordings, MAX_RECORDINGS);
}

fn prune_excess_files(sorted_oldest_first: &[PathBuf], max_keep: usize) {
    let excess = sorted_oldest_first.len().saturating_sub(max_keep);
    for oldest in &sorted_oldest_first[..excess] {
        if let Err(e) = fs::remove_file(oldest) {
            tracing::warn!("Failed to delete old recording: {}", e);
        } else {
            tracing::debug!("Deleted old recording: {}", oldest.display());
        }
    }
}

/// Retrieves all recordings ordered by most recent first.
pub fn get_all_recordings() -> Result<Vec<PathBuf>> {
    let mut recordings = list_recording_files()?;
    recordings.reverse();
    Ok(recordings)
}

fn list_recording_files() -> Result<Vec<PathBuf>> {
    let recordings_dir = crate::app_dirs::recordings_dir()?;
    let entries = fs::read_dir(&recordings_dir)?;
    let mut recordings: Vec<PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.is_file() && path.file_name()?.to_str()?.starts_with("ostt-recording-") {
                Some(path)
            } else {
                None
            }
        })
        .collect();

    recordings.sort();
    Ok(recordings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_excess_files_keeps_exact_limit_and_deletes_all_older_excess() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..13 {
            let path = dir.path().join(format!("ostt-recording-{i:02}.mp3"));
            fs::write(&path, b"audio").unwrap();
            paths.push(path);
        }

        prune_excess_files(&paths, 10);

        for (i, path) in paths.iter().enumerate() {
            if i < 3 {
                assert!(!path.exists(), "oldest recording {i} should be deleted");
            } else {
                assert!(path.exists(), "recent recording {i} should be kept");
            }
        }
    }
}
