//! Transcription history storage and viewing.
//!
//! Manages persistent storage of all transcriptions with SQLite,
//! and provides an interactive terminal UI for browsing and selecting
//! past transcriptions.

pub mod history_view;
pub mod storage;

pub use storage::{HistoryManager, TranscriptionEntry};

pub(crate) fn save_transcription(text: &str) -> anyhow::Result<Option<i64>> {
    let mut history_manager = HistoryManager::new(&crate::app_dirs::data_dir())?;
    match history_manager.save_transcription(text) {
        Ok(id) => Ok(Some(id)),
        Err(err) => {
            tracing::warn!("Failed to save transcription to history: {}", err);
            Ok(None)
        }
    }
}
