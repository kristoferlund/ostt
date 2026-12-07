use super::AudioRecorder;
use crate::app_dirs::recordings_dir;
use crate::audio::output_format::EncodePlan;
use anyhow::Context;
use std::path::PathBuf;

pub(crate) fn save_recording(
    audio_recorder: &mut AudioRecorder,
    output_format: &str,
) -> anyhow::Result<Option<PathBuf>> {
    tracing::debug!("Stopping recording and saving audio...");

    let plan = EncodePlan::resolve(output_format, || super::find_ffmpeg().is_ok());
    let extension = plan.extension();
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f");
    let filename = format!("ostt-recording-{timestamp}.{extension}");
    let filepath = recordings_dir()
        .context("failed to get recordings directory")?
        .join(&filename);

    audio_recorder
        .stop_recording(Some(filepath.clone()), &plan)
        .inspect_err(|e| {
            tracing::error!("Failed to save recording: {}", e);
        })
        .context("failed to stop recorder and encode audio")?;

    if !filepath.exists() {
        tracing::warn!("Recording stopped before any audio was captured");
        return Ok(None);
    }

    tracing::info!("Recording saved to: {}", filepath.display());
    Ok(Some(filepath))
}
