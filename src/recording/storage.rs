use super::AudioRecorder;
use crate::app_dirs::recordings_dir;
use crate::audio::output_format::EncodePlan;
use anyhow::Context;
use std::fs::File;
use std::io::{BufWriter, ErrorKind};
use std::path::{Path, PathBuf};

pub(crate) fn save_recording(
    audio_recorder: &mut AudioRecorder,
    output_format: &str,
) -> anyhow::Result<Option<PathBuf>> {
    tracing::debug!("Stopping recording and saving audio...");

    let plan = EncodePlan::resolve(output_format, || super::find_ffmpeg().is_ok());
    let filepath = recordings_dir()
        .context("failed to get recordings directory")?
        .join(new_recording_name(plan.extension()));

    let saved = audio_recorder
        .stop_recording(Some(filepath), &plan)
        .inspect_err(|e| {
            tracing::error!("Failed to save recording: {}", e);
        })
        .context("failed to stop recorder and encode audio")?;

    match &saved {
        Some(filepath) => tracing::info!("Recording saved to: {}", filepath.display()),
        None => tracing::warn!("Recording stopped before any audio was captured"),
    }
    Ok(saved)
}

fn new_recording_name(extension: &str) -> String {
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f");
    format!("ostt-recording-{timestamp}.{extension}")
}

/// Keeps a copy of the audio file `source` as the newest recording.
pub(crate) fn keep_file(source: &Path) -> anyhow::Result<PathBuf> {
    let extension = source
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|ext| (1..=8).contains(&ext.len()))
        .filter(|ext| ext.chars().all(|ch| ch.is_ascii_alphanumeric()))
        .unwrap_or("audio");
    keep(extension, |file| {
        // Not `fs::copy`, which on macOS also copies the modification time
        // that recordings are ordered by.
        let copied = std::io::copy(&mut File::open(source)?, file)?;
        anyhow::ensure!(copied > 0, "{} is empty", source.display());
        Ok(())
    })
}

/// Keeps mono s16le `pcm` as the newest recording.
pub(crate) fn keep_pcm(pcm: &[u8], sample_rate: u32) -> anyhow::Result<PathBuf> {
    keep("wav", |file| {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(BufWriter::new(file), spec)?;
        for sample in pcm.as_chunks::<2>().0 {
            writer.write_sample(i16::from_le_bytes(*sample))?;
        }
        Ok(writer.finalize()?)
    })
}

/// Saves what `write` writes as the newest recording, readable only by this
/// user, and removes recordings beyond the ones OSTT keeps.
fn keep(
    extension: &str,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
) -> anyhow::Result<PathBuf> {
    let dir = recordings_dir().context("failed to get recordings directory")?;
    let mut temp = tempfile::Builder::new()
        .prefix(".ostt-keep-")
        .tempfile_in(&dir)?;
    write(temp.as_file_mut())?;
    let path = loop {
        let path = dir.join(new_recording_name(extension));
        match temp.persist_noclobber(&path) {
            Ok(_) => break path,
            // Another ostt saved one in the same millisecond.
            Err(err) if err.error.kind() == ErrorKind::AlreadyExists => temp = err.file,
            Err(err) => return Err(err.error.into()),
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    super::recording_history::prune_old_recordings(Some(&path));
    tracing::info!("Recording saved to: {}", path.display());
    Ok(path)
}
