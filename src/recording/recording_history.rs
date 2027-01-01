//! Recording history management for retry and replay functionality.
//!
//! Manages audio recording files stored in the recordings directory.
//! Files are named with timestamps for automatic chronological sorting.

use anyhow::Result;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Files recordings are written to before they get their name. One this old is
/// left over from an ostt that was ended meanwhile.
const TEMP_PREFIX: &str = ".ostt-";
const MAX_TEMP_AGE: Duration = Duration::from_secs(3600);

/// Maximum number of saved recordings retained in the recordings directory.
const MAX_RECORDINGS: usize = 10;

/// Cleans up old recordings to keep only the 10 most recent.
///
/// If `keep` is provided, that path is never deleted even when filesystem
/// timestamps tie (e.g. a recording just written before transcription starts).
pub fn prune_old_recordings(keep: Option<&Path>) {
    remove_leftovers();
    let recordings = match list_recording_files() {
        Ok(recordings) => recordings,
        Err(err) => {
            tracing::warn!("Failed to list recordings for cleanup: {}", err);
            return;
        }
    };

    prune_excess_files(&recordings, MAX_RECORDINGS, keep);
}

fn remove_leftovers() {
    let Ok(entries) = crate::app_dirs::recordings_dir().and_then(|dir| Ok(fs::read_dir(dir)?))
    else {
        return;
    };
    for entry in entries.flatten() {
        let is_temp = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX));
        let age = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        if is_temp && age.is_some_and(|age| age > MAX_TEMP_AGE) {
            if let Err(err) = fs::remove_file(entry.path()) {
                tracing::warn!("Failed to delete an unfinished recording: {err}");
            }
        }
    }
}

fn prune_excess_files(sorted_oldest_first: &[PathBuf], max_keep: usize, keep: Option<&Path>) {
    let excess = sorted_oldest_first.len().saturating_sub(max_keep);
    if excess == 0 {
        return;
    }
    let mut deleted = 0;
    for candidate in sorted_oldest_first {
        if deleted >= excess {
            break;
        }
        if keep.is_some_and(|protected| candidate.as_path() == protected) {
            continue;
        }
        if let Err(e) = fs::remove_file(candidate) {
            tracing::warn!("Failed to delete old recording: {}", e);
        } else {
            tracing::debug!("Deleted old recording: {}", candidate.display());
            deleted += 1;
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
    list_recording_files_in(&recordings_dir)
}

/// Lists recordings in `dir` ordered oldest-first by modification time (with
/// filename as tie-breaker), so mixed pre-upgrade local-time and UTC filenames
/// or DST/timezone changes still sort in true chronological order.
fn list_recording_files_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(dir)?;
    let mut recordings: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.is_file() && path.file_name()?.to_str()?.starts_with("ostt-recording-") {
                let modified = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Some((modified, path))
            } else {
                None
            }
        })
        .collect();

    recordings.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(recordings.into_iter().map(|(_, path)| path).collect())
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

        prune_excess_files(&paths, 10, None);

        for (i, path) in paths.iter().enumerate() {
            if i < 3 {
                assert!(!path.exists(), "oldest recording {i} should be deleted");
            } else {
                assert!(path.exists(), "recent recording {i} should be kept");
            }
        }
    }

    /// Upgrading in a UTC+ timezone leaves older local-time filenames that sort
    /// lexicographically *after* newer UTC filenames. Ordering by mtime and
    /// protecting the just-saved path must keep the new recording intact.
    #[test]
    fn newer_utc_recording_is_never_pruned_behind_older_local_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let base_time = SystemTime::now() - std::time::Duration::from_secs(600);
        let mut old_local_paths = Vec::new();
        for i in 0..10u64 {
            let path = dir
                .path()
                .join(format!("ostt-recording-20261130-14{i:02}00-000.mp3"));
            let file = fs::File::create(&path).unwrap();
            file.set_modified(base_time + std::time::Duration::from_secs(i * 10))
                .unwrap();
            old_local_paths.push(path);
        }

        // Lexicographically earlier (12:15 UTC vs 14:00 local), but written later.
        let new_utc_path = dir.path().join("ostt-recording-20261130-121500-000.mp3");
        let new_file = fs::File::create(&new_utc_path).unwrap();
        new_file
            .set_modified(base_time + std::time::Duration::from_secs(500))
            .unwrap();

        let listed = list_recording_files_in(dir.path()).unwrap();
        assert_eq!(listed.last().unwrap(), &new_utc_path);

        prune_excess_files(&listed, 10, Some(&new_utc_path));
        assert!(
            new_utc_path.exists(),
            "new UTC recording must not be pruned"
        );
        assert!(
            !old_local_paths[0].exists(),
            "oldest pre-upgrade local recording should be pruned"
        );
        for kept in &old_local_paths[1..] {
            assert!(kept.exists());
        }
    }

    #[test]
    fn prune_excess_files_never_deletes_protected_path_on_timestamp_tie() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..11 {
            let path = dir.path().join(format!("ostt-recording-{i:02}.mp3"));
            fs::write(&path, b"audio").unwrap();
            paths.push(path);
        }

        // Even if the protected file happens to sit at index 0, skip it and delete index 1.
        prune_excess_files(&paths, 10, Some(&paths[0]));
        assert!(paths[0].exists());
        assert!(!paths[1].exists());
    }
}
