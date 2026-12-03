//! Transcribe a pre-recorded audio file without recording.
//!
//! Accepts an audio file path and transcribes it using the configured provider/model,
//! reusing the same transcription pipeline as the `record` command.

use super::output;
use crate::process;
use crate::{config, history, transcription};
use std::path::PathBuf;

/// Handles transcription of a pre-recorded audio file.
///
/// Transcribes the given audio file using the currently configured provider and model.
/// Supports the same output options as `record` and `retry`.
///
/// # Arguments
/// * `file` - Path to the audio file to transcribe
/// * `clipboard` - If true, copy to clipboard instead of stdout
/// * `output_file` - Optional file path to write output to instead of stdout
/// * `process` - Optional processing action: None = no processing, Some("") = show picker, Some(id) = use action
pub async fn handle_transcribe(
    config_data: &config::OsttConfig,
    options: TranscribeOptions<'_>,
) -> Result<(), anyhow::Error> {
    tracing::info!("=== ostt Transcribe Command ===");

    let TranscribeOptions {
        file,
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
    // Validate the input file exists
    if !file.exists() {
        return Err(anyhow::anyhow!("Audio file not found: {}", file.display()));
    }

    tracing::info!("Transcribing file: {}", file.display());

    let context = transcription::build_context(config_data, model_override, param_overrides)?;

    // Transcribe
    tracing::debug!("Starting transcription...");
    let transcription_started = std::time::Instant::now();
    let text = transcription::transcribe(&context.config, &file)
        .await
        .map_err(|e| {
            tracing::error!("Transcription failed: {e}");
            anyhow::anyhow!("Transcription failed: {e}")
        })?;
    let transcription_ms = output::elapsed_ms(transcription_started);

    let raw_text = crate::text::apply_replace(text.trim(), &config_data.text.replace)?;
    tracing::debug!("Transcription completed: {}", raw_text);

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
    output::deliver_transcription_result(result, outcome, json, has_explicit_target, |text| {
        output::write_text(
            text,
            output_file,
            clipboard,
            paste,
            &config_data.output.paste,
            "Output text",
        )
    })
}

pub struct TranscribeOptions<'a> {
    pub file: PathBuf,
    pub clipboard: bool,
    pub paste: bool,
    pub output_file: Option<String>,
    pub process: Option<String>,
    pub attachment: Option<&'a std::path::Path>,
    pub model_override: Option<config::SelectedModel>,
    pub param_overrides: &'a [String],
    pub json: bool,
}
