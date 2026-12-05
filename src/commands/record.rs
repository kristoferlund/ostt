//! Audio recording and transcription.
//!
//! Handles audio recording with real-time waveform visualization, optional transcription,
//! and history management. Supports external triggers via SIGUSR1 signal.

use crate::config::{OsttConfig, ProcessAction, SelectedModel};
use crate::history;
use crate::keywords;
use crate::process::{self, process_view::PickerResult};
use crate::recording::{
    active::ActiveRecordingGuard, recording_history, storage, AudioRecorder, RecordingCommand,
    RecordingTui,
};
use crate::transcription::TranscriptionAnimation;
use anyhow::Context;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Handles audio recording and optional transcription.
///
/// Records audio with real-time waveform visualization, optionally transcribes the recording,
/// and saves to history. Supports external triggers via SIGUSR1 signal.
pub async fn handle_record(config: &OsttConfig, options: RecordOptions<'_>) -> anyhow::Result<()> {
    let RecordOptions {
        clipboard,
        paste,
        output_file,
        process,
        attachment,
        model_override,
        param_overrides,
        json,
    } = options;
    super::output::reject_picker_for_json(json.then_some("--format json"), process.as_deref())?;
    tracing::info!("=== ostt Audio Recorder Started ===");
    tracing::info!(
        "Configuration loaded: device={}, peak_threshold={}%, reference_level={}",
        config.audio.device,
        config.audio.peak_volume_threshold,
        config.audio.reference_level_db
    );

    let mut tui = RecordingTui::new_pending_audio(config)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to initialize recording UI")?;
    process::check_requested_action(&config.process, process.as_deref())
        .and_then(|()| run_record_preflight(config, model_override.clone(), param_overrides))
        .context("record preflight failed")
        .map_err(|err| show_recording_error(&mut tui, "Setup Error", err, json))?;
    let term = Arc::new(AtomicBool::new(false));

    let mut audio_recorder = AudioRecorder::new(config);
    audio_recorder
        .start_recording()
        .context("failed to start audio recording")
        .map_err(|err| show_audio_startup_error(&mut tui, err, json))?;
    let actual_sample_rate = audio_recorder.sample_rate();
    tui.set_sample_rate(actual_sample_rate);

    // External popup/launcher integrations use SIGUSR1 to finish the active recording.
    let mut active_recording_guard =
        ActiveRecordingGuard::start(term.clone()).context("failed to mark recorder as active")?;

    // Cancel means discard the in-memory samples; only a transcribe action persists audio.
    if !run_recording_loop(&mut tui, &mut audio_recorder, actual_sample_rate, &term)
        .map_err(|err| show_recording_error(&mut tui, "Recording Error", err, json))?
    {
        return finish_recording_without_output(&mut tui);
    }

    // Remove recording.pid now so new launcher invocations won't target this
    // process, while keeping the SIGUSR1 handler installed until handle_record
    // returns so an in-flight signal cannot kill ostt mid-save/transcribe.
    active_recording_guard.remove_pid_file();

    let output_format = resolve_recording_output_format(config, model_override.as_ref());
    let Some(filepath) = storage::save_recording(&mut audio_recorder, &output_format)
        .context("failed to save recording")
        .map_err(|err| show_recording_error(&mut tui, "Recording Error", err, json))?
    else {
        return finish_recording_without_output(&mut tui);
    };

    // Prune only after a real recording was saved so cancellation cannot mutate history.
    recording_history::prune_old_recordings(Some(&filepath));

    let transcription_context =
        crate::transcription::build_context(config, model_override, param_overrides)
            .context("failed to build transcription context")
            .map_err(|err| show_recording_error(&mut tui, "Transcription Error", err, json))?;
    let model_id = transcription_context.selected_model.model_id.clone();
    let filepath_str = filepath.to_string_lossy().to_string();

    let (raw_text, history_id, transcription_ms) = match transcribe_recording_with_animation(
        &mut tui,
        transcription_context.config,
        &model_id,
        &filepath_str,
    )
    .await
    {
        Ok((text, transcription_ms)) => {
            let raw_text = crate::text::apply_replace(text.trim(), &config.text.replace)?;
            let history_id = history::save_transcription(&raw_text)?;
            (raw_text, history_id, transcription_ms)
        }
        Err(e) => {
            return handle_transcription_failure(
                &mut tui,
                json,
                e,
                |tui, message| show_recording_message(tui, "Transcription Error", message),
                finish_recording_without_output,
            );
        }
    };

    let outcome = if process.is_some() && !raw_text.trim().is_empty() {
        match process::select_requested_action(&config.process, process.as_deref(), |actions| {
            pick_action_id_with_recording_tui(&mut tui, actions)
        })
        .context("failed to select process action")
        .map_err(|err| show_recording_error(&mut tui, "Processing Error", err, json))?
        {
            Some(action) => {
                run_process_action_with_animation(
                    &mut tui,
                    &config.process,
                    action,
                    &raw_text,
                    attachment,
                    json,
                )
                .await
            }
            None => process::ProcessOutcome::NotRun,
        }
    } else {
        process::ProcessOutcome::NotRun
    };

    let result = super::output::TranscriptionResult::new(
        &transcription_context.selected_model,
        raw_text,
        history_id,
        transcription_ms,
        &outcome,
    );

    finish_recording_with_result(
        &mut tui,
        result,
        outcome,
        json,
        output_file,
        clipboard,
        paste,
        &config.output.paste,
    )
}

pub struct RecordOptions<'a> {
    pub clipboard: bool,
    pub paste: bool,
    pub output_file: Option<String>,
    pub process: Option<String>,
    pub attachment: Option<&'a std::path::Path>,
    pub model_override: Option<SelectedModel>,
    pub param_overrides: &'a [String],
    pub json: bool,
}

fn show_recording_error(
    tui: &mut RecordingTui,
    title: &str,
    error: anyhow::Error,
    json: bool,
) -> anyhow::Error {
    if json {
        if let Err(cleanup_err) = tui.cleanup() {
            tracing::warn!("Failed to clean up recording UI: {cleanup_err}");
        }
        return error;
    }
    let message = format_recording_error(&error);
    show_recording_message(tui, title, &message);
    error
}

/// Handles a failed transcription in `record` mode.
///
/// In human mode, transcription failure is shown in the TUI and treated as
/// non-fatal (exit 0) so the saved recording remains in history.
/// In `--format json` mode, the TUI closes without blocking and an error is
/// returned (exit 1, empty stdout) so callers do not try to parse empty output.
/// A transcription the user cancelled is not an error: like a cancelled
/// recording, it exits 0 with empty stdout.
fn handle_transcription_failure<T>(
    tui: &mut T,
    json: bool,
    error: anyhow::Error,
    show_error: impl FnOnce(&mut T, &str),
    cleanup: impl FnOnce(&mut T) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    tracing::warn!("Transcription failed: {}", error);
    if json {
        cleanup(tui)?;
        if error.is::<TranscriptionCancelled>() {
            return Ok(());
        }
        return Err(crate::error::ProviderError(error).into());
    }
    let message = format_recording_error(&error);
    show_error(tui, &message);
    cleanup(tui)
}

#[derive(Debug, thiserror::Error)]
#[error("Transcription cancelled")]
struct TranscriptionCancelled;

#[derive(Debug, thiserror::Error)]
#[error("local model '{provider}/{model}' is unavailable")]
struct LocalModelUnavailable {
    provider: String,
    model: String,
    #[source]
    source: anyhow::Error,
}

fn run_record_preflight(
    config: &OsttConfig,
    model_override: Option<SelectedModel>,
    param_overrides: &[String],
) -> anyhow::Result<()> {
    run_record_preflight_with_ffmpeg_check(
        config,
        model_override,
        param_overrides,
        crate::recording::ffmpeg::find_ffmpeg,
    )
}

fn run_record_preflight_with_ffmpeg_check<F>(
    config: &OsttConfig,
    model_override: Option<SelectedModel>,
    param_overrides: &[String],
    find_ffmpeg: F,
) -> anyhow::Result<()>
where
    F: FnOnce() -> anyhow::Result<std::path::PathBuf>,
{
    let preflight_context =
        crate::transcription::build_preflight_context(config, model_override, param_overrides)?;
    if crate::transcription::TranscriptionProvider::is_local_id(
        &preflight_context.selected_model.provider_id,
    ) {
        crate::transcription::local_models::resolve_installed_model_path(
            &preflight_context.selected_model.model_id,
        )
        .map_err(|err| LocalModelUnavailable {
            provider: preflight_context.selected_model.provider_id.clone(),
            model: preflight_context.selected_model.model_id.clone(),
            source: err.into(),
        })?;
    }

    let output_format =
        resolve_recording_output_format(config, Some(&preflight_context.selected_model));
    find_ffmpeg().map_err(|err| {
        anyhow::anyhow!("ffmpeg is required to save recordings as '{output_format}': {err}")
    })?;

    Ok(())
}

fn show_audio_startup_error(
    tui: &mut RecordingTui,
    error: anyhow::Error,
    json: bool,
) -> anyhow::Error {
    if json {
        if let Err(cleanup_err) = tui.cleanup() {
            tracing::warn!("Failed to clean up recording UI: {cleanup_err}");
        }
        return error;
    }
    let message = format_recording_error(&error);
    show_recording_message(tui, "Audio Device Error", &message);
    crate::notifier::notify_error(
        "Audio Device Error",
        &audio_startup_notification_body(&error),
    );
    error
}

fn audio_startup_notification_body(error: &anyhow::Error) -> String {
    let searchable = error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    audio_startup_next_step(&searchable)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string())
}

fn show_recording_message(tui: &mut RecordingTui, title: &str, message: &str) {
    if let Err(display_err) = tui.show_error(title, message) {
        tracing::warn!("Failed to show recording error in TUI: {display_err}");
    }
}

fn format_recording_error(error: &anyhow::Error) -> String {
    let primary = error.to_string();
    let details = error
        .chain()
        .skip(1)
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    let mut message = format!("Primary error: {primary}");

    if !details.is_empty() {
        message.push_str("\n\nCaused by: ");
        message.push_str(&details.join(" -> "));

        if details.len() > 1 {
            if let Some(root_cause) = details.last() {
                message.push_str("\nRoot cause: ");
                message.push_str(root_cause);
            }
        }
    }

    let searchable = if details.is_empty() {
        primary
    } else {
        format!("{primary}\n{}", details.join("\n"))
    };

    if let Some(next_step) = record_error_next_step(&searchable) {
        message.push_str("\n\nNext step: ");
        message.push_str(next_step);
    }

    message
}

fn record_error_next_step(error_text: &str) -> Option<&'static str> {
    audio_startup_next_step(error_text)
}

fn audio_startup_next_step(error_text: &str) -> Option<&'static str> {
    let normalized = error_text.to_ascii_lowercase();

    if cfg!(target_os = "macos")
        && (normalized.contains("permission")
            || normalized.contains("access denied")
            || normalized.contains("permission denied")
            || normalized.contains("not permitted"))
    {
        return Some(
            "Grant microphone access to your terminal app in System Settings > Privacy & Security > Microphone, then retry.",
        );
    }

    if normalized.contains("no longer available") {
        return Some("The default audio device may not support input. Run 'ostt config list-devices' to find your input device, then set it with 'ostt config'.");
    }

    if normalized.contains("no audio input device") {
        return Some("Connect or enable a microphone, then retry.");
    }

    if normalized.contains("audio input device") && normalized.contains("not found") {
        return Some("Run 'ostt config list-devices' and update [audio].device, then retry.");
    }

    if normalized.contains("input device configuration") {
        return Some("Select a working input device with 'ostt config list-devices', then retry.");
    }

    if normalized.contains("no audio data received") {
        return Some(
            "The device opened but delivered nothing, which usually means the audio stack never linked the capture stream. On PipeWire/PulseAudio check 'pactl list source-outputs' (a Source of 4294967295 means unlinked), and test the device directly with 'arecord' or 'parecord'.",
        );
    }

    if normalized.contains("audio input stream") {
        return Some(
            "Check that your microphone is available and not blocked by another app, then retry.",
        );
    }

    None
}

fn resolve_recording_output_format(
    config: &OsttConfig,
    model_override: Option<&SelectedModel>,
) -> String {
    let selected_model = model_override.cloned().or_else(|| {
        match (
            config.transcription.provider.as_ref(),
            config.transcription.model.as_ref(),
        ) {
            (Some(provider_id), Some(model_id)) => Some(SelectedModel {
                provider_id: provider_id.clone(),
                model_id: model_id.clone(),
            }),
            _ => None,
        }
    });

    selected_model
        .as_ref()
        .map(|selected_model| crate::config::resolve_output_format(config, selected_model))
        .unwrap_or_else(|| config.audio.output_format.clone())
}

fn finish_recording_without_output(tui: &mut RecordingTui) -> anyhow::Result<()> {
    tui.cleanup()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to clean up recording UI")?;
    tracing::info!("=== ostt Audio Recorder Exited Successfully ===");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_recording_with_result(
    tui: &mut RecordingTui,
    result: super::output::TranscriptionResult,
    outcome: process::ProcessOutcome,
    json: bool,
    output_file: Option<String>,
    clipboard: bool,
    paste: bool,
    paste_config: &crate::config::PasteConfig,
) -> anyhow::Result<()> {
    let has_explicit_target = output_file.is_some() || clipboard || paste;
    finish_recording_with_handlers(
        || {
            tui.cleanup()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to clean up recording UI")
        },
        result,
        outcome,
        json,
        has_explicit_target,
        |text| {
            write_record_output(text, output_file, clipboard, paste, paste_config)
                .context("failed to write recording output")
        },
        super::output::write_json_stdout,
    )
}

fn finish_recording_with_handlers(
    cleanup: impl FnOnce() -> anyhow::Result<()>,
    result: super::output::TranscriptionResult,
    outcome: process::ProcessOutcome,
    json: bool,
    has_explicit_target: bool,
    deliver_text: impl FnOnce(&str) -> anyhow::Result<()>,
    write_json: impl FnOnce(&super::output::TranscriptionResult) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    cleanup()?;
    super::output::deliver_transcription_result_with_json_writer(
        result,
        outcome,
        json,
        has_explicit_target,
        deliver_text,
        write_json,
    )?;
    tracing::info!("=== ostt Audio Recorder Exited Successfully ===");
    Ok(())
}

/// How long to wait for the first buffer from the capture device before giving
/// up. A device can open successfully and never deliver a sample (a session
/// manager that fails to link the stream, for example), which looks exactly
/// like a silent room unless it is called out.
const NO_SIGNAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn run_recording_loop(
    tui: &mut RecordingTui,
    audio_recorder: &mut AudioRecorder,
    actual_sample_rate: u32,
    term: &AtomicBool,
) -> anyhow::Result<bool> {
    tracing::debug!(
        "Entering recording loop. Press 'Enter' to transcribe or 'Escape'/'q' to cancel."
    );

    let mut frame_count = 0u64;
    let stream_started = std::time::Instant::now();
    let mut signal_seen = false;
    loop {
        if let Some(err) = audio_recorder.take_stream_error() {
            return Err(crate::error::AudioDeviceError::new(format!(
                "audio input stream from device '{}' failed: {err}",
                audio_recorder.device()
            ))
            .into());
        }

        if !signal_seen {
            match audio_recorder.first_buffer_frames() {
                Some(frames) => {
                    tracing::info!("First samples received from audio device ({frames} frames)");
                    signal_seen = true;
                }
                None if stream_started.elapsed() >= NO_SIGNAL_TIMEOUT => {
                    return Err(no_signal_error(audio_recorder.device()));
                }
                None => {}
            }
        }

        if term.load(Ordering::Relaxed) {
            tracing::debug!("Received SIGUSR1: transcribing via external trigger");
            return Ok(true);
        }

        match tui.handle_input().map_err(|e| {
            tracing::error!("Input handling error: {}", e);
            anyhow::anyhow!(e.to_string())
        })? {
            RecordingCommand::Continue => {
                frame_count += 1;
                if frame_count.is_multiple_of(60) {
                    let sample_count = audio_recorder.sample_count();
                    let duration_secs = sample_count as f32 / actual_sample_rate as f32;
                    tracing::debug!("Recording: {:.1}s recorded", duration_secs);
                }

                let recent =
                    audio_recorder.recent_samples((actual_sample_rate as usize / 20).max(2048));
                tui.render_waveform(&recent, audio_recorder.take_true_peak())
                    .map_err(|e| anyhow::anyhow!(e.to_string()))
                    .context("failed to render recording waveform")?;
            }
            RecordingCommand::Transcribe => return Ok(true),
            RecordingCommand::Cancel => return Ok(false),
            RecordingCommand::TogglePause => {
                audio_recorder.toggle_pause();
                tui.is_paused = audio_recorder.is_paused();
                let recent =
                    audio_recorder.recent_samples((actual_sample_rate as usize / 20).max(2048));
                tui.render_waveform(&recent, audio_recorder.take_true_peak())
                    .map_err(|e| anyhow::anyhow!(e.to_string()))
                    .context("failed to render recording waveform")?;
            }
        }
    }
}

/// Builds the "device opened but delivers nothing" error.
fn no_signal_error(device: &str) -> anyhow::Error {
    crate::error::AudioDeviceError::new(format!(
        "no audio data received from device '{device}' after {}s - the device opened but is not delivering samples",
        NO_SIGNAL_TIMEOUT.as_secs()
    ))
    .into()
}

fn pick_action_id_with_recording_tui(
    tui: &mut RecordingTui,
    actions: &[ProcessAction],
) -> anyhow::Result<Option<String>> {
    // The picker is the same screen `ostt process` shows, in its own session.
    tui.suspend();
    let picked = process::process_view::show_action_picker(actions);
    tui.resume().map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(match picked? {
        PickerResult::Selected(id) => Some(id),
        PickerResult::Cancelled => None,
    })
}

async fn run_process_action_with_animation(
    tui: &mut RecordingTui,
    process_config: &crate::config::ProcessConfig,
    action: ProcessAction,
    text: &str,
    attachment: Option<&std::path::Path>,
    json: bool,
) -> process::ProcessOutcome {
    let action_id = action.id.clone();
    let report_error = |tui: &mut RecordingTui, err: anyhow::Error| {
        if json {
            err
        } else {
            show_recording_error(tui, "Processing Error", err, false)
        }
    };
    let keywords = match keywords::load_keywords().context("failed to load keywords") {
        Ok(keywords) => keywords,
        Err(err) => {
            let err = report_error(tui, err);
            return process::ProcessOutcome::Failed {
                action: action_id,
                error: err,
                duration_ms: 0,
            };
        }
    };
    let mut animation = TranscriptionAnimation::new(80);
    animation.set_status_label("Processing...");

    let task_agents = process_config.agents.clone();
    let task_text = text.to_string();
    let task_attachment = attachment.map(std::path::Path::to_path_buf);
    let poll_started = std::time::Instant::now();
    let task_handle = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let result = process::execute_action(
            &task_agents,
            &action,
            &task_text,
            &keywords,
            task_attachment.as_deref(),
        )
        .await;
        (result, super::output::elapsed_ms(started))
    });

    loop {
        if let Err(e) = tui.render_transcription_animation(&mut animation) {
            tracing::warn!("Failed to render animation: {}", e);
        }

        if task_handle.is_finished() {
            break;
        }

        match tui
            .cancel_requested(std::time::Duration::from_millis(50))
            .map_err(|e| anyhow::anyhow!(e.to_string()))
        {
            Ok(true) => {
                tracing::info!("Processing cancelled by user");
                task_handle.abort();
                return process::ProcessOutcome::NotRun;
            }
            Ok(false) => {}
            Err(err) => {
                task_handle.abort();
                let err = report_error(tui, err);
                return process::ProcessOutcome::Failed {
                    action: action_id,
                    error: err,
                    duration_ms: super::output::elapsed_ms(poll_started),
                };
            }
        }
    }

    match task_handle.await {
        Ok((Ok(text), duration_ms)) => process::ProcessOutcome::Succeeded {
            action: action_id,
            text,
            duration_ms,
        },
        Ok((Err(e), duration_ms)) => {
            let err = report_error(tui, e);
            process::ProcessOutcome::Failed {
                action: action_id,
                error: err,
                duration_ms,
            }
        }
        Err(e) => {
            let err = report_error(tui, anyhow::anyhow!("Processing task failed: {e}"));
            process::ProcessOutcome::Failed {
                action: action_id,
                error: err,
                duration_ms: super::output::elapsed_ms(poll_started),
            }
        }
    }
}

fn write_record_output(
    output_text: &str,
    output_file: Option<String>,
    clipboard: bool,
    paste: bool,
    paste_config: &crate::config::PasteConfig,
) -> anyhow::Result<()> {
    if paste {
        crate::paste::spawn_detached_paste_helper(output_text).inspect_err(|err| {
            crate::notifier::notify_error_if_popup_context("Paste Failed", &err.to_string());
        })?;
        tracing::debug!("Transcription sent to detached paste helper");
        return Ok(());
    }

    super::output::write_text(
        output_text,
        output_file,
        clipboard,
        paste,
        paste_config,
        "Transcription",
    )
}

async fn transcribe_recording_with_animation(
    tui: &mut RecordingTui,
    transcription_config: crate::transcription::TranscriptionConfig,
    model_id: &str,
    audio_filename: &str,
) -> anyhow::Result<(String, u64)> {
    use crate::transcription;

    tracing::debug!(
        "Starting transcription with model '{}' for file '{}'",
        model_id,
        audio_filename
    );

    let mut animation = TranscriptionAnimation::new(80);
    animation.set_status_label("Transcribing...");

    let filename = audio_filename.to_string();
    let transcription_handle = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let result = transcription::transcribe(&transcription_config, filename.as_ref()).await;
        (result, super::output::elapsed_ms(started))
    });

    let mut cancelled = false;
    loop {
        if let Err(e) = tui.render_transcription_animation(&mut animation) {
            tracing::warn!("Failed to render animation: {}", e);
        }

        if transcription_handle.is_finished() {
            break;
        }

        if tui
            .cancel_requested(std::time::Duration::from_millis(50))
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
        {
            tracing::info!("Transcription cancelled by user");
            transcription_handle.abort();
            cancelled = true;
            break;
        }
    }

    if cancelled {
        return Err(TranscriptionCancelled.into());
    }

    match transcription_handle.await {
        Ok((Ok(text), duration_ms)) => {
            let trimmed_text = text.trim().to_string();
            tracing::debug!("Transcription completed: {}", trimmed_text);

            // Return the transcription text and timing to be output after TUI cleanup
            Ok((trimmed_text, duration_ms))
        }
        Ok((Err(e), _)) => {
            tracing::error!("Transcription failed: {}", e);
            Err(e)
        }
        Err(e) => {
            tracing::error!("Transcription task failed: {}", e);
            Err(anyhow::anyhow!("Transcription task failed: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProviderConfig, ProviderModelConfig, ProviderSettings};
    use indexmap::IndexMap;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{env, ffi::OsString, fs, path::PathBuf};

    struct EnvGuard {
        home: Option<OsString>,
        xdg_config_home: Option<OsString>,
        xdg_data_home: Option<OsString>,
        dir: PathBuf,
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            crate::transcription::local_models::set_test_models_dir(None);
            restore_env("HOME", self.home.clone());
            restore_env("XDG_CONFIG_HOME", self.xdg_config_home.clone());
            restore_env("XDG_DATA_HOME", self.xdg_data_home.clone());
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn restore_env(key: &str, value: Option<OsString>) {
        if let Some(value) = value {
            env::set_var(key, value);
        } else {
            env::remove_var(key);
        }
    }

    fn isolated_env() -> EnvGuard {
        let home = env::var_os("HOME");
        let xdg_config_home = env::var_os("XDG_CONFIG_HOME");
        let xdg_data_home = env::var_os("XDG_DATA_HOME");
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-record-preflight-test-{unique}"));
        crate::transcription::local_models::set_test_models_dir(Some(dir.join("models")));
        env::set_var("HOME", &dir);
        env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
        env::set_var("XDG_DATA_HOME", dir.join(".local").join("share"));

        EnvGuard {
            home,
            xdg_config_home,
            xdg_data_home,
            dir,
        }
    }

    fn ffmpeg_ok() -> anyhow::Result<PathBuf> {
        Ok(PathBuf::from("/usr/bin/ffmpeg"))
    }

    fn command_config() -> OsttConfig {
        let mut config = OsttConfig::default();
        config.transcription.provider = Some("command".to_string());
        config.transcription.model = Some("test-profile".to_string());
        config.provider_configs.insert(
            "command".to_string(),
            ProviderConfig {
                models: IndexMap::from([(
                    "test-profile".to_string(),
                    ProviderModelConfig {
                        settings: ProviderSettings {
                            command: Some(
                                "definitely-not-an-installed-ostt-test-command {audio_path}"
                                    .to_string(),
                            ),
                            ..ProviderSettings::default()
                        },
                        ..ProviderModelConfig::default()
                    },
                )]),
                ..ProviderConfig::default()
            },
        );
        config
    }

    fn http_config() -> OsttConfig {
        let mut config = OsttConfig::default();
        config.transcription.provider = Some("http".to_string());
        config.transcription.model = Some("test-profile".to_string());
        config.provider_configs.insert(
            "http".to_string(),
            ProviderConfig {
                models: IndexMap::from([(
                    "test-profile".to_string(),
                    ProviderModelConfig {
                        settings: ProviderSettings {
                            endpoint: Some("http://127.0.0.1:9/transcribe".to_string()),
                            ..ProviderSettings::default()
                        },
                        ..ProviderModelConfig::default()
                    },
                )]),
                ..ProviderConfig::default()
            },
        );
        config
    }

    #[test]
    fn audio_startup_error_includes_primary_details_and_next_step() {
        let error = anyhow::anyhow!("No audio input device available")
            .context("failed to start audio recording");

        let message = format_recording_error(&error);

        assert!(message.contains("Primary error: failed to start audio recording"));
        assert!(message.contains("Caused by: No audio input device available"));
        assert!(message.contains("Next step: Connect or enable a microphone, then retry."));
    }

    #[test]
    fn no_signal_error_points_below_ostt_at_the_audio_stack() {
        // The reporter's device opened fine and delivered nothing for days;
        // without naming the audio stack the obvious conclusion is "ostt is
        // broken", which is what cost them a long debugging session.
        let error = no_signal_error("default");
        assert_eq!(
            crate::error::classify(&error),
            crate::error::ErrorKind::AudioDevice
        );

        let message = format_recording_error(&error);

        assert!(message.contains("no audio data received from device 'default'"));
        assert!(message.contains(&format!("after {}s", NO_SIGNAL_TIMEOUT.as_secs())));
        assert!(message.contains("pactl list source-outputs"));
    }

    #[test]
    fn stream_failure_during_recording_gets_a_next_step() {
        // A stream that dies mid-recording used to reach the log only, leaving
        // the TUI sitting at a flat waveform.
        let error =
            anyhow::anyhow!("audio input stream from device 'default' failed: backend error");

        let message = format_recording_error(&error);

        assert!(message.contains("Check that your microphone is available"));
    }

    #[test]
    fn recording_error_includes_cause_chain_and_root_cause() {
        let error = anyhow::anyhow!("ffmpeg exited with code 1")
            .context("audio encoding failed")
            .context("failed to stop recorder and encode audio")
            .context("failed to save recording");

        let message = format_recording_error(&error);

        assert!(message.contains("Primary error: failed to save recording"));
        assert!(message.contains(
            "Caused by: failed to stop recorder and encode audio -> audio encoding failed -> ffmpeg exited with code 1"
        ));
        assert!(message.contains("Root cause: ffmpeg exited with code 1"));
    }

    #[test]
    fn audio_startup_error_guides_configured_device_not_found() {
        let error = anyhow::anyhow!(
            "Audio input device 'Missing Mic' not found. Use 'ostt config list-devices' to see available devices."
        )
        .context("failed to start audio recording");

        let message = format_recording_error(&error);

        assert!(message.contains("Run 'ostt config list-devices' and update [audio].device"));
    }

    #[test]
    fn audio_startup_error_mentions_macos_microphone_permission_when_likely() {
        let error = anyhow::anyhow!("permission denied")
            .context("Failed to create audio input stream")
            .context("failed to start audio recording");

        let message = format_recording_error(&error);

        if cfg!(target_os = "macos") {
            assert!(message.contains(
                "Grant microphone access to your terminal app in System Settings > Privacy & Security > Microphone, then retry."
            ));
        } else {
            assert!(!message.contains("Privacy & Security > Microphone"));
        }
    }

    #[test]
    fn record_preflight_reports_no_selected_model_before_ffmpeg_check() {
        let config = OsttConfig::default();

        let err =
            run_record_preflight_with_ffmpeg_check(&config, None, &[], ffmpeg_ok).unwrap_err();
        assert_eq!(
            crate::error::classify(&err),
            crate::error::ErrorKind::NoModelSelected
        );
        let err = err.to_string();

        assert!(err.contains("No transcription model selected"));
        assert!(err.contains("ostt auth"));
        assert!(err.contains("ostt model"));
    }

    #[test]
    fn record_preflight_reports_missing_cloud_api_key() {
        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = isolated_env();
        let mut config = OsttConfig::default();
        config.transcription.provider = Some("openai".to_string());
        config.transcription.model = Some("gpt-4o-transcribe".to_string());

        let err =
            run_record_preflight_with_ffmpeg_check(&config, None, &[], ffmpeg_ok).unwrap_err();
        assert_eq!(
            crate::error::classify(&err),
            crate::error::ErrorKind::MissingApiKey
        );
        let err = err.to_string();

        assert!(err.contains("No API key for OpenAI"));
        assert!(err.contains("ostt auth"));
        assert!(err.contains("ostt model"));
    }

    /// Scribe v3's secondary language codes need a primary `language_code`,
    /// which may be set once for all ElevenLabs models or per run. Each config
    /// section is incomplete on its own, so the rule only holds once the
    /// provider section, model section and `--param` overrides are combined.
    #[test]
    fn record_preflight_checks_scribe_v3_primary_language_across_config_sections() {
        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = isolated_env();
        crate::config::save_api_key("elevenlabs", "test-key").expect("save elevenlabs key");
        let split_config = r#"
            [audio]
            device = "default"

            [transcription]
            provider = "elevenlabs"
            model = "scribe_v3"

            [elevenlabs.params]
            language_code = "en"

            [elevenlabs.scribe_v3.params]
            secondary_language_codes = ["de"]
            "#;

        let config: OsttConfig = toml::from_str(split_config).unwrap();
        run_record_preflight_with_ffmpeg_check(&config, None, &[], ffmpeg_ok)
            .expect("provider language_code should cover the model's secondary codes");

        let without_primary = split_config.replace("language_code = \"en\"", "");
        let config: OsttConfig = toml::from_str(&without_primary).unwrap();
        let err = run_record_preflight_with_ffmpeg_check(&config, None, &[], ffmpeg_ok)
            .unwrap_err()
            .to_string();
        assert!(err.contains("secondary_language_codes requires language_code"));

        let per_run = ["language_code=en".to_string()];
        run_record_preflight_with_ffmpeg_check(&config, None, &per_run, ffmpeg_ok)
            .expect("--param language_code should cover the model's secondary codes");
    }

    #[test]
    fn record_preflight_reports_missing_local_model_file() {
        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = isolated_env();
        let mut config = OsttConfig::default();
        config.transcription.provider = Some("whisper".to_string());
        config.transcription.model = Some("missing-local-model".to_string());

        let err =
            run_record_preflight_with_ffmpeg_check(&config, None, &[], ffmpeg_ok).unwrap_err();
        assert_eq!(
            crate::error::classify(&err),
            crate::error::ErrorKind::ModelNotDownloaded
        );
        let err = format!("{err:#}");

        assert!(err.contains("local model 'whisper/missing-local-model' is unavailable"));
        assert!(err.contains("not downloaded"));
    }

    #[test]
    fn record_preflight_does_not_probe_custom_provider_runtime_targets() {
        let command_config = command_config();
        run_record_preflight_with_ffmpeg_check(&command_config, None, &[], ffmpeg_ok)
            .expect("command provider should not probe executable availability");

        let http_config = http_config();
        run_record_preflight_with_ffmpeg_check(&http_config, None, &[], ffmpeg_ok)
            .expect("http provider should not probe endpoint reachability");
    }

    #[test]
    fn record_preflight_reports_missing_ffmpeg() {
        let config = command_config();

        let err = run_record_preflight_with_ffmpeg_check(&config, None, &[], || {
            Err(anyhow::anyhow!("ffmpeg not found. Please install ffmpeg."))
        })
        .unwrap_err()
        .to_string();

        assert!(err.contains("ffmpeg is required to save recordings as"));
        assert!(err.contains("ffmpeg not found"));
    }

    #[test]
    fn record_json_cleans_up_tui_before_writing_output_and_covers_all_outcomes() {
        use std::cell::RefCell;
        use std::io::Write;

        let model = SelectedModel {
            provider_id: "parakeet".to_string(),
            model_id: "parakeet-ultra".to_string(),
        };

        // 1. No action
        let events = RefCell::new(Vec::new());
        let mut stdout = Vec::new();
        let outcome = process::ProcessOutcome::NotRun;
        let result = super::super::output::TranscriptionResult::new(
            &model,
            "raw text".into(),
            Some(10),
            345,
            &outcome,
        );
        finish_recording_with_handlers(
            || {
                events.borrow_mut().push("cleanup");
                Ok(())
            },
            result,
            outcome,
            true,
            false,
            |_| {
                events.borrow_mut().push("deliver");
                Ok(())
            },
            |result| {
                events.borrow_mut().push("json");
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap();
        assert_eq!(*events.borrow(), vec!["cleanup", "json"]);
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["text"], "raw text");
        assert_eq!(parsed["raw_text"], "raw text");
        assert_eq!(parsed["model"], "parakeet/parakeet-ultra");
        assert_eq!(parsed["provider"], "parakeet");
        assert_eq!(parsed["model_id"], "parakeet-ultra");
        assert_eq!(parsed["history_id"], 10);
        assert!(parsed["process"].is_null());
        assert_eq!(parsed["timing"]["transcription_ms"], 345);
        assert!(parsed["timing"]["process_ms"].is_null());

        // 2. Successful action + explicit target (-o / -c / --paste): cleanup runs before delivery & JSON
        let events = RefCell::new(Vec::new());
        let mut stdout = Vec::new();
        let mut delivered = String::new();
        let outcome = process::ProcessOutcome::Succeeded {
            action: "clean".into(),
            text: "Clean text.".into(),
            duration_ms: 900,
        };
        let result = super::super::output::TranscriptionResult::new(
            &model,
            "raw text".into(),
            Some(11),
            400,
            &outcome,
        );
        finish_recording_with_handlers(
            || {
                events.borrow_mut().push("cleanup");
                Ok(())
            },
            result,
            outcome,
            true,
            true,
            |text| {
                events.borrow_mut().push("deliver");
                delivered = text.to_string();
                Ok(())
            },
            |result| {
                events.borrow_mut().push("json");
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap();
        assert_eq!(*events.borrow(), vec!["cleanup", "deliver", "json"]);
        assert_eq!(delivered, "Clean text.");
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["text"], "Clean text.");
        assert_eq!(parsed["raw_text"], "raw text");
        assert_eq!(parsed["process"]["action"], "clean");
        assert_eq!(parsed["process"]["status"], "ok");
        assert!(parsed["process"]["error"].is_null());
        assert_eq!(parsed["timing"]["process_ms"], 900);

        // 3. Failed action: cleanup runs, unprocessed text delivered, JSON written, returns ProcessingFailed
        let events = RefCell::new(Vec::new());
        let mut stdout = Vec::new();
        let mut delivered = String::new();
        let outcome = process::ProcessOutcome::Failed {
            action: "clean".into(),
            error: anyhow::anyhow!("boom"),
            duration_ms: 250,
        };
        let result = super::super::output::TranscriptionResult::new(
            &model,
            "raw text".into(),
            Some(12),
            410,
            &outcome,
        );
        let err = finish_recording_with_handlers(
            || {
                events.borrow_mut().push("cleanup");
                Ok(())
            },
            result,
            outcome,
            true,
            true,
            |text| {
                events.borrow_mut().push("deliver");
                delivered = text.to_string();
                Ok(())
            },
            |result| {
                events.borrow_mut().push("json");
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap_err();
        assert_eq!(*events.borrow(), vec!["cleanup", "deliver", "json"]);
        assert_eq!(delivered, "raw text");
        assert!(err.is::<process::ProcessingFailed>());
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["text"], "raw text");
        assert_eq!(parsed["raw_text"], "raw text");
        assert_eq!(parsed["process"]["action"], "clean");
        assert_eq!(parsed["process"]["status"], "failed");
        assert_eq!(parsed["process"]["error"], "boom");
        assert_eq!(parsed["timing"]["process_ms"], 250);
    }

    #[test]
    fn record_text_mode_and_error_short_circuits_behave_as_expected() {
        let model = SelectedModel {
            provider_id: "parakeet".to_string(),
            model_id: "parakeet-ultra".to_string(),
        };

        // Text mode delivers text without writing JSON and propagates ProcessingFailed.
        let mut delivered = String::new();
        let mut json_called = false;
        let outcome = process::ProcessOutcome::Failed {
            action: "clean".into(),
            error: anyhow::anyhow!("agent failed"),
            duration_ms: 50,
        };
        let result = super::super::output::TranscriptionResult::new(
            &model,
            "raw text".into(),
            Some(1),
            100,
            &outcome,
        );
        let err = finish_recording_with_handlers(
            || Ok(()),
            result,
            outcome,
            false,
            false,
            |text| {
                delivered = text.to_string();
                Ok(())
            },
            |_| {
                json_called = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(delivered, "raw text");
        assert!(!json_called);
        assert!(err.is::<process::ProcessingFailed>());

        // Cleanup failure aborts before delivery or JSON output.
        let mut deliver_called = false;
        let mut json_called = false;
        let outcome = process::ProcessOutcome::NotRun;
        let result = super::super::output::TranscriptionResult::new(
            &model,
            "raw text".into(),
            Some(1),
            100,
            &outcome,
        );
        let err = finish_recording_with_handlers(
            || Err(anyhow::anyhow!("tty gone")),
            result,
            outcome,
            true,
            true,
            |_| {
                deliver_called = true;
                Ok(())
            },
            |_| {
                json_called = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("tty gone"));
        assert!(!deliver_called);
        assert!(!json_called);
    }

    #[test]
    fn record_transcription_failure_returns_err_in_json_mode_and_ok_in_text_mode() {
        // JSON mode: does not show blocking TUI error, cleans up, and returns Err (exit 1).
        let mut state = (false, false);
        let err = handle_transcription_failure(
            &mut state,
            true,
            anyhow::anyhow!("provider down"),
            |s, _| s.0 = true,
            |s| {
                s.1 = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(state, (false, true));
        assert_eq!(err.to_string(), "Transcription failed");
        assert_eq!(
            crate::error::classify(&err),
            crate::error::ErrorKind::ProviderError
        );
        assert!(format!("{err:#}").contains("provider down"));

        // JSON mode user-cancelled transcription is a cancel, like a cancelled
        // recording: no blocking TUI error, cleanup, exit 0 with empty stdout.
        let mut state = (false, false);
        handle_transcription_failure(
            &mut state,
            true,
            TranscriptionCancelled.into(),
            |s, _| s.0 = true,
            |s| {
                s.1 = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(state, (false, true));

        // Human mode: shows TUI error, cleans up, and exits 0 (non-fatal).
        let mut state = (false, false);
        handle_transcription_failure(
            &mut state,
            false,
            anyhow::anyhow!("provider down"),
            |s, msg| s.0 = msg.contains("provider down"),
            |s| {
                s.1 = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(state, (true, true));
    }

    #[tokio::test]
    async fn handle_record_rejects_action_picker_with_json_before_opening_tui() {
        let config = OsttConfig::default();
        let err = handle_record(
            &config,
            RecordOptions {
                clipboard: false,
                paste: false,
                output_file: None,
                process: Some(String::new()),
                attachment: None,
                model_override: None,
                param_overrides: &[],
                json: true,
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--format json"), "{err}");
    }
}
