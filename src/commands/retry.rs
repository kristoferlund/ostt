//! Retry transcription of a previous recording without re-recording audio.

use super::output;
use crate::process;
use crate::recording::recording_history;
use crate::{config, history, transcription};

/// Retries transcription of a previous recording.
///
/// Allows users to re-transcribe a recording with the same or different settings.
/// Useful when transcription failed due to network issues, API key problems, etc.
///
/// # Arguments
/// * `recording_index` - Optional index of recording to retry (1 = most recent, None = most recent)
/// * `clipboard` - If true, copy to clipboard instead of stdout
/// * `output_file` - Optional file path to write output to instead of stdout
/// * `process` - Optional processing action: None = no processing, Some("") = show picker, Some(id) = use action
pub async fn handle_retry(
    config_data: &config::OsttConfig,
    options: RetryOptions<'_>,
) -> Result<(), anyhow::Error> {
    tracing::info!("=== ostt Retry Command ===");

    let RetryOptions {
        recording_index,
        clipboard,
        paste,
        output_file,
        process,
        attachment,
        model_override,
        param_overrides,
        json,
    } = options;

    output::reject_picker_for_json(json, process.as_deref())?;
    process::check_requested_action(&config_data.process, process.as_deref())?;
    let all_recordings = recording_history::get_all_recordings()?;

    if all_recordings.is_empty() {
        return Err(anyhow::anyhow!("No recordings found in history"));
    }

    // Get recording by index (1-indexed, where 1 is most recent)
    let index = recording_index.unwrap_or(1);
    if index < 1 {
        return Err(crate::error::InvalidArguments::new(format!(
            "Recording index out of range. Available recordings: 1-{}",
            all_recordings.len()
        ))
        .into());
    }
    if index > all_recordings.len() {
        return Err(anyhow::anyhow!(
            "Recording index out of range. Available recordings: 1-{}",
            all_recordings.len()
        ));
    }

    let audio_path = &all_recordings[index - 1];

    if !audio_path.exists() {
        return Err(crate::error::AudioFileNotFound(audio_path.clone()).into());
    }

    tracing::info!("Retrying transcription for recording #{}", index);

    let context = transcription::build_context(config_data, model_override, param_overrides)?;

    // Transcribe
    tracing::debug!("Starting transcription for retry...");
    let transcription_started = std::time::Instant::now();
    match transcription::transcribe(&context.config, audio_path).await {
        Ok(text) => {
            let transcription_ms = output::elapsed_ms(transcription_started);
            let raw_text = crate::text::apply_replace(text.trim(), &config_data.text.replace)?;
            tracing::debug!("Retry transcription completed: {}", raw_text);

            let history_id = history::save_transcription(&raw_text)?;
            let outcome = process::run_requested_action(
                &config_data.process,
                &raw_text,
                &context.keywords,
                process.as_deref(),
                attachment,
            )
            .await;
            let result = output::TranscriptionResult::new(
                &context.selected_model,
                raw_text,
                history_id,
                transcription_ms,
                &outcome,
            );
            let has_explicit_target = output_file.is_some() || clipboard || paste;
            output::deliver_transcription_result(
                result,
                outcome,
                json,
                has_explicit_target,
                |text| {
                    output::write_text(
                        text,
                        output_file,
                        clipboard,
                        paste,
                        &config_data.output.paste,
                        "Output text",
                    )
                },
            )
        }
        Err(e) => {
            tracing::error!("Retry transcription failed: {e}");
            Err(crate::error::ProviderError(e).into())
        }
    }
}

pub struct RetryOptions<'a> {
    pub recording_index: Option<usize>,
    pub clipboard: bool,
    pub paste: bool,
    pub output_file: Option<String>,
    pub process: Option<String>,
    pub attachment: Option<&'a std::path::Path>,
    pub model_override: Option<config::SelectedModel>,
    pub param_overrides: &'a [String],
    pub json: bool,
}
