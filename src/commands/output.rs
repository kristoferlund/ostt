use crate::clipboard::copy_to_clipboard;
use crate::config::{PasteConfig, SelectedModel};
use crate::process::ProcessOutcome;
use anyhow::Context;
use serde::Serialize;
use std::io::Write;
use std::time::Instant;

/// Structured result emitted for `--format json` on `transcribe`, `retry`, and `record`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct TranscriptionResult {
    pub(crate) text: String,
    pub(crate) raw_text: String,
    pub(crate) model: String,
    pub(crate) provider: String,
    pub(crate) model_id: String,
    pub(crate) history_id: Option<i64>,
    pub(crate) process: Option<ProcessResult>,
    pub(crate) timing: TranscriptionTiming,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProcessResult {
    pub(crate) action: String,
    pub(crate) status: ProcessStatus,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProcessStatus {
    Ok,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct TranscriptionTiming {
    pub(crate) transcription_ms: u64,
    pub(crate) process_ms: Option<u64>,
}

impl TranscriptionResult {
    pub(crate) fn new(
        selected_model: &SelectedModel,
        raw_text: String,
        history_id: Option<i64>,
        transcription_ms: u64,
        outcome: &ProcessOutcome,
    ) -> Self {
        let text = outcome.delivered_text(&raw_text).to_string();
        let (process, process_ms) = match outcome {
            ProcessOutcome::NotRun => (None, None),
            ProcessOutcome::Succeeded {
                action,
                duration_ms,
                ..
            } => (
                Some(ProcessResult {
                    action: action.clone(),
                    status: ProcessStatus::Ok,
                    error: None,
                }),
                Some(*duration_ms),
            ),
            ProcessOutcome::Failed {
                action,
                error,
                duration_ms,
            } => (
                Some(ProcessResult {
                    action: action.clone(),
                    status: ProcessStatus::Failed,
                    error: Some(format!("{error:#}")),
                }),
                Some(*duration_ms),
            ),
        };

        Self {
            text,
            raw_text,
            model: format!("{}/{}", selected_model.provider_id, selected_model.model_id),
            provider: selected_model.provider_id.clone(),
            model_id: selected_model.model_id.clone(),
            history_id,
            process,
            timing: TranscriptionTiming {
                transcription_ms,
                process_ms,
            },
        }
    }
}

pub(crate) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Rejects the interactive action picker when `json_flag` (e.g. `--format
/// json`) asks for JSON output.
pub(crate) fn reject_picker_for_json(
    json_flag: Option<&str>,
    process: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(flag) = json_flag.filter(|_| process == Some("")) {
        return Err(crate::error::InvalidArguments::usage(format!(
            "Cannot combine {flag} with the interactive action picker (-p without an action). Pass an action ID, e.g. '-p clean'."
        ))
        .into());
    }
    Ok(())
}

pub(crate) fn write_json_stdout(result: &TranscriptionResult) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", serde_json::to_string_pretty(result)?)?;
    Ok(())
}

pub(crate) fn deliver_transcription_result(
    result: TranscriptionResult,
    outcome: ProcessOutcome,
    json: bool,
    has_explicit_target: bool,
    deliver_text: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    deliver_transcription_result_with_json_writer(
        result,
        outcome,
        json,
        has_explicit_target,
        deliver_text,
        write_json_stdout,
    )
}

pub(crate) fn deliver_transcription_result_with_json_writer(
    result: TranscriptionResult,
    outcome: ProcessOutcome,
    json: bool,
    has_explicit_target: bool,
    deliver_text: impl FnOnce(&str) -> anyhow::Result<()>,
    write_json: impl FnOnce(&TranscriptionResult) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !json || has_explicit_target {
        deliver_text(&result.text)?;
    }
    if json {
        write_json(&result)?;
    }
    outcome.into_result()
}

pub(crate) fn write_text(
    output_text: &str,
    output_file: Option<String>,
    clipboard: bool,
    paste: bool,
    paste_config: &PasteConfig,
    label: &str,
) -> anyhow::Result<()> {
    let request = WriteTextRequest {
        output_text,
        output_file,
        clipboard,
        paste,
        paste_config,
        label,
    };
    write_text_with_handlers(request, copy_to_clipboard, crate::paste::paste_text)
}

struct WriteTextRequest<'a> {
    output_text: &'a str,
    output_file: Option<String>,
    clipboard: bool,
    paste: bool,
    paste_config: &'a PasteConfig,
    label: &'a str,
}

fn write_text_with_handlers<C, P>(
    request: WriteTextRequest<'_>,
    mut copy_to_clipboard: C,
    mut paste_text: P,
) -> anyhow::Result<()>
where
    C: FnMut(&str) -> anyhow::Result<()>,
    P: FnMut(&str, &PasteConfig) -> anyhow::Result<()>,
{
    let WriteTextRequest {
        output_text,
        output_file,
        clipboard,
        paste,
        paste_config,
        label,
    } = request;

    if let Some(file_path) = output_file {
        std::fs::write(&file_path, output_text).map_err(|err| {
            tracing::warn!("Failed to write to file '{file_path}': {err}");
            anyhow::anyhow!("Failed to write to file '{file_path}': {err}")
        })?;
        tracing::debug!("{label} written to file: {file_path}");
    } else if clipboard {
        copy_to_clipboard(output_text)
            .with_context(|| format!("failed to copy {label} to clipboard"))
            .inspect_err(|err| {
                crate::notifier::notify_error_if_popup_context(
                    "Clipboard Failed",
                    &err.to_string(),
                );
            })?;
        tracing::debug!("{label} copied to clipboard");
    } else if paste {
        paste_text(output_text, paste_config).inspect_err(|err| {
            crate::notifier::notify_error_if_popup_context("Paste Failed", &err.to_string());
        })?;
        tracing::debug!("{label} pasted to focused app");
    } else {
        println!("{output_text}");
        tracing::debug!("{label} printed to stdout");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_clipboard_failure_returns_user_visible_error() {
        let config = PasteConfig::default();

        let err = write_text_with_handlers(
            WriteTextRequest {
                output_text: "hello",
                output_file: None,
                clipboard: true,
                paste: false,
                paste_config: &config,
                label: "Output text",
            },
            |_| Err(anyhow::anyhow!("no clipboard backend")),
            |_, _| Ok(()),
        )
        .unwrap_err();

        assert!(err
            .to_string()
            .contains("failed to copy Output text to clipboard"));
    }

    fn test_model() -> SelectedModel {
        SelectedModel {
            provider_id: "parakeet".to_string(),
            model_id: "parakeet-ultra".to_string(),
        }
    }

    #[test]
    fn json_result_preserves_null_optional_fields_when_no_action_ran() {
        let outcome = ProcessOutcome::NotRun;
        let result = TranscriptionResult::new(&test_model(), "hello".into(), None, 812, &outcome);
        let mut stdout = Vec::new();
        let mut text_delivered = false;

        deliver_transcription_result_with_json_writer(
            result,
            outcome,
            true,
            false,
            |_| {
                text_delivered = true;
                Ok(())
            },
            |result| {
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap();

        assert!(
            !text_delivered,
            "stdout text must not be written in JSON mode"
        );
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj.len(), 8);
        assert_eq!(parsed["text"], "hello");
        assert_eq!(parsed["raw_text"], "hello");
        assert_eq!(parsed["model"], "parakeet/parakeet-ultra");
        assert_eq!(parsed["provider"], "parakeet");
        assert_eq!(parsed["model_id"], "parakeet-ultra");
        assert!(obj.contains_key("history_id") && parsed["history_id"].is_null());
        assert!(obj.contains_key("process") && parsed["process"].is_null());
        assert_eq!(parsed["timing"]["transcription_ms"], 812);
        assert!(
            parsed["timing"]
                .as_object()
                .unwrap()
                .contains_key("process_ms")
                && parsed["timing"]["process_ms"].is_null()
        );
    }

    #[test]
    fn json_result_with_explicit_target_delivers_text_and_prints_json() {
        let outcome = ProcessOutcome::Succeeded {
            action: "clean".to_string(),
            text: "Hello.".to_string(),
            duration_ms: 2410,
        };
        let result =
            TranscriptionResult::new(&test_model(), "hello".into(), Some(412), 812, &outcome);
        let mut stdout = Vec::new();
        let mut delivered = String::new();

        deliver_transcription_result_with_json_writer(
            result,
            outcome,
            true,
            true,
            |text| {
                delivered = text.to_string();
                Ok(())
            },
            |result| {
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap();

        assert_eq!(delivered, "Hello.");
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["text"], "Hello.");
        assert_eq!(parsed["raw_text"], "hello");
        assert_eq!(parsed["history_id"], 412);
        assert_eq!(parsed["process"]["action"], "clean");
        assert_eq!(parsed["process"]["status"], "ok");
        assert!(parsed["process"]["error"].is_null());
        assert_eq!(parsed["timing"]["transcription_ms"], 812);
        assert_eq!(parsed["timing"]["process_ms"], 2410);
    }

    #[test]
    fn json_result_on_failed_action_delivers_unprocessed_text_prints_json_and_returns_exit_3_error()
    {
        let outcome = ProcessOutcome::Failed {
            action: "clean".to_string(),
            error: anyhow::anyhow!("root cause").context("failed to read prompt"),
            duration_ms: 500,
        };
        let result =
            TranscriptionResult::new(&test_model(), "raw words".into(), Some(42), 120, &outcome);
        let mut stdout = Vec::new();
        let mut delivered = String::new();

        let err = deliver_transcription_result_with_json_writer(
            result,
            outcome,
            true,
            true,
            |text| {
                delivered = text.to_string();
                Ok(())
            },
            |result| {
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap_err();

        assert!(err.is::<crate::process::ProcessingFailed>());
        assert_eq!(delivered, "raw words");
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["text"], "raw words");
        assert_eq!(parsed["raw_text"], "raw words");
        assert_eq!(parsed["process"]["action"], "clean");
        assert_eq!(parsed["process"]["status"], "failed");
        // Preserves full anyhow cause chain so clients see why processing failed.
        assert_eq!(
            parsed["process"]["error"],
            "failed to read prompt: root cause"
        );
        assert_eq!(parsed["timing"]["process_ms"], 500);
    }

    #[test]
    fn json_is_not_printed_if_explicit_delivery_fails() {
        let outcome = ProcessOutcome::NotRun;
        let result = TranscriptionResult::new(&test_model(), "hello".into(), Some(1), 50, &outcome);
        let mut stdout = Vec::new();

        let err = deliver_transcription_result_with_json_writer(
            result,
            outcome,
            true,
            true,
            |_| Err(anyhow::anyhow!("disk full")),
            |result| {
                Ok(writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(result)?
                )?)
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("disk full"));
        assert!(stdout.is_empty());
    }

    #[test]
    fn json_result_preserves_slashes_in_model_id() {
        let model = SelectedModel {
            provider_id: "berget".to_string(),
            model_id: "openai/whisper-large-v3".to_string(),
        };
        let outcome = ProcessOutcome::NotRun;
        let result = TranscriptionResult::new(&model, "hej".into(), Some(7), 200, &outcome);
        let parsed = serde_json::to_value(&result).unwrap();
        assert_eq!(parsed["model"], "berget/openai/whisper-large-v3");
        assert_eq!(parsed["provider"], "berget");
        assert_eq!(parsed["model_id"], "openai/whisper-large-v3");
    }
}
