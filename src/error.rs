//! Structured error types, classification, and JSON error formatting.
//!
//! When a command is invoked with `--format json` or `--format jsonl`, failures
//! are emitted on stderr as a single JSON object:
//! `{"error": {"kind": "...", "message": "...", "causes": [...]}}`.
//! Without a JSON format, stderr keeps the standard `Error: ...` layout.

use crate::process::{ProcessingFailed, PROCESSING_FAILED_EXIT};
use crate::transcription::local_models::ModelError;
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

/// Exit code for CLI argument/usage errors (matches clap's exit status).
pub const INVALID_ARGUMENTS_EXIT: u8 = 2;

static JSON_ERRORS: AtomicBool = AtomicBool::new(false);

/// Controls whether [`print_error`] formats errors as JSON on stderr.
pub(crate) fn set_json_errors(enabled: bool) {
    JSON_ERRORS.store(enabled, Ordering::Release);
}

/// Returns whether structured JSON error output is enabled for this run.
pub fn json_errors_enabled() -> bool {
    JSON_ERRORS.load(Ordering::Acquire)
}

/// Stable machine-readable error categories for CLI clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NoModelSelected,
    ModelNotFound,
    ModelNotDownloaded,
    MissingApiKey,
    AudioFileNotFound,
    AudioDevice,
    ProviderError,
    ProcessFailed,
    StreamingNotSupported,
    DaemonBusy,
    InvalidArguments,
    Other,
}

/// No transcription model is currently selected.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NoModelSelected(pub String);

/// A requested provider, cloud model, or external profile was not found.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ModelNotFound(pub String);

/// A cloud provider is missing its required API key.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MissingApiKey(pub String);

/// The requested audio file does not exist on disk.
#[derive(Debug, thiserror::Error)]
#[error("Audio file not found: {}", .0.display())]
pub struct AudioFileNotFound(pub PathBuf);

/// An audio input device or capture stream failure.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AudioDeviceError {
    pub message: String,
    #[source]
    pub source: Option<anyhow::Error>,
}

impl AudioDeviceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    pub fn with_source(message: impl Into<String>, source: anyhow::Error) -> Self {
        Self {
            message: message.into(),
            source: Some(source),
        }
    }
}

/// Transcription failed inside the configured provider or local runtime.
#[derive(Debug, thiserror::Error)]
#[error("Transcription failed")]
pub struct ProviderError(#[source] pub anyhow::Error);

/// Streaming transcription was requested, but the selected model does not support it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StreamingNotSupported(pub String);

/// The local daemon's model is in use by a stream, or a stream was requested
/// while the model was in use.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DaemonBusy(pub String);

/// Invalid CLI flags, option combinations, or parameter values.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct InvalidArguments {
    pub message: String,
    pub exit_code: u8,
}

impl InvalidArguments {
    /// Creates a runtime argument error that preserves exit code 1.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
        }
    }

    /// Creates a CLI usage error that exits with status 2.
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: INVALID_ARGUMENTS_EXIT,
        }
    }

    /// Converts a clap parse/validation error into a structured usage error (exit 2).
    pub fn from_clap(err: &clap::Error) -> Self {
        let rendered = err.to_string();
        let without_usage = rendered
            .split("\n\nUsage:")
            .next()
            .unwrap_or(rendered.as_str());
        let trimmed = without_usage
            .split("\n\nFor more information, try ")
            .next()
            .unwrap_or(without_usage)
            .trim();
        let message = trimmed.strip_prefix("error: ").unwrap_or(trimmed).trim();
        let exit_code = u8::try_from(err.exit_code()).unwrap_or(INVALID_ARGUMENTS_EXIT);
        Self {
            message: message.to_string(),
            exit_code,
        }
    }
}

/// Walks the error cause chain using typed downcasts and returns the stable [`ErrorKind`].
///
/// Specific domain errors take precedence over the broader [`ProviderError`] wrapper so
/// e.g. a local `ModelError::NotDownloaded` inside a transcription call classifies as
/// `model_not_downloaded` rather than `provider_error`.
pub fn classify(err: &anyhow::Error) -> ErrorKind {
    for cause in err.chain() {
        if cause.is::<ProcessingFailed>() {
            return ErrorKind::ProcessFailed;
        }
        if cause.is::<NoModelSelected>() {
            return ErrorKind::NoModelSelected;
        }
        if let Some(model_err) = cause.downcast_ref::<ModelError>() {
            match model_err {
                ModelError::NotFound(_) => return ErrorKind::ModelNotFound,
                ModelError::NotDownloaded(_) | ModelError::FileNotFound(_) => {
                    return ErrorKind::ModelNotDownloaded;
                }
                ModelError::LoadFailed(_) | ModelError::RegistryUnavailable => {}
            }
        }
        if cause.is::<ModelNotFound>() {
            return ErrorKind::ModelNotFound;
        }
        if cause.is::<MissingApiKey>() {
            return ErrorKind::MissingApiKey;
        }
        if cause.is::<AudioFileNotFound>() {
            return ErrorKind::AudioFileNotFound;
        }
        if cause.is::<AudioDeviceError>() {
            return ErrorKind::AudioDevice;
        }
        if cause.is::<StreamingNotSupported>() {
            return ErrorKind::StreamingNotSupported;
        }
        if cause.is::<DaemonBusy>() {
            return ErrorKind::DaemonBusy;
        }
        if cause.is::<InvalidArguments>() {
            return ErrorKind::InvalidArguments;
        }
    }

    if err.chain().any(|cause| cause.is::<ProviderError>()) {
        return ErrorKind::ProviderError;
    }

    ErrorKind::Other
}

#[derive(Debug, Serialize)]
struct ErrorEnvelope {
    error: StructuredError,
}

#[derive(Debug, Serialize)]
struct StructuredError {
    kind: ErrorKind,
    message: String,
    causes: Vec<String>,
}

/// Formats `err` as the single-line JSON error envelope emitted on stderr.
pub fn format_error_json(err: &anyhow::Error) -> String {
    let envelope = ErrorEnvelope {
        error: StructuredError {
            kind: classify(err),
            message: err.to_string(),
            causes: err.chain().skip(1).map(ToString::to_string).collect(),
        },
    };
    serde_json::to_string(&envelope).expect("ErrorEnvelope serialization is infallible")
}

/// Formats `err` for human-readable stderr output, preserving the single-line
/// `Error: Transcription failed: <cause>` layout for [`ProviderError`].
pub(crate) fn format_error_human(err: &anyhow::Error) -> String {
    if let Some(provider_err) = err.downcast_ref::<ProviderError>() {
        format!("Error: Transcription failed: {:?}", provider_err.0)
    } else {
        format!("Error: {err:?}")
    }
}

/// Prints `err` to stderr, either as structured JSON (when `--format json`
/// was active) or in the standard `Error: ...` human layout.
pub fn print_error(err: &anyhow::Error) {
    if json_errors_enabled() {
        eprintln!("{}", format_error_json(err));
    } else {
        eprintln!("{}", format_error_human(err));
    }
}

/// Determines the process exit code for `err`.
pub fn exit_code(err: &anyhow::Error) -> ExitCode {
    for cause in err.chain() {
        if cause.is::<ProcessingFailed>() {
            return ExitCode::from(PROCESSING_FAILED_EXIT);
        }
        if let Some(invalid) = cause.downcast_ref::<InvalidArguments>() {
            return ExitCode::from(invalid.exit_code);
        }
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_identifies_every_error_kind_through_context_chains() {
        let cases: Vec<(anyhow::Error, ErrorKind)> = vec![
            (
                anyhow::Error::new(NoModelSelected("no model".into())).context("preflight"),
                ErrorKind::NoModelSelected,
            ),
            (
                anyhow::Error::new(ModelNotFound("unknown model".into())),
                ErrorKind::ModelNotFound,
            ),
            (
                anyhow::Error::new(ProviderError(ModelError::NotFound("bad".into()).into())),
                ErrorKind::ModelNotFound,
            ),
            (
                anyhow::Error::new(ProviderError(
                    ModelError::NotDownloaded("turbo".into()).into(),
                )),
                ErrorKind::ModelNotDownloaded,
            ),
            (
                anyhow::Error::new(ProviderError(
                    ModelError::FileNotFound(PathBuf::from("/tmp/m.bin")).into(),
                )),
                ErrorKind::ModelNotDownloaded,
            ),
            (
                anyhow::Error::new(MissingApiKey("No API key for OpenAI".into()))
                    .context("record preflight failed"),
                ErrorKind::MissingApiKey,
            ),
            (
                anyhow::Error::new(AudioFileNotFound(PathBuf::from("missing.wav"))),
                ErrorKind::AudioFileNotFound,
            ),
            (
                anyhow::Error::new(AudioDeviceError::new("No audio input device available"))
                    .context("failed to start audio recording"),
                ErrorKind::AudioDevice,
            ),
            (
                anyhow::Error::new(ProviderError(anyhow::anyhow!("HTTP 500"))),
                ErrorKind::ProviderError,
            ),
            (
                anyhow::Error::new(ProcessingFailed(anyhow::anyhow!("agent failed"))),
                ErrorKind::ProcessFailed,
            ),
            (
                anyhow::Error::new(ProviderError(
                    StreamingNotSupported("model does not stream".into()).into(),
                )),
                ErrorKind::StreamingNotSupported,
            ),
            (
                anyhow::Error::new(ProviderError(DaemonBusy("busy".into()).into())),
                ErrorKind::DaemonBusy,
            ),
            (
                anyhow::Error::new(InvalidArguments::usage("bad flag")),
                ErrorKind::InvalidArguments,
            ),
            (anyhow::anyhow!("unexpected failure"), ErrorKind::Other),
        ];

        for (err, expected) in cases {
            assert_eq!(classify(&err), expected, "for error: {err:?}");
        }
    }

    #[test]
    fn format_error_json_matches_contract_with_and_without_causes() {
        let err = anyhow::Error::new(MissingApiKey("No API key for OpenAI".into()));
        let parsed: serde_json::Value = serde_json::from_str(&format_error_json(&err)).unwrap();
        assert_eq!(parsed["error"]["kind"], "missing_api_key");
        assert_eq!(parsed["error"]["message"], "No API key for OpenAI");
        assert_eq!(parsed["error"]["causes"], serde_json::json!([]));

        let chained = anyhow::Error::new(ProviderError(
            anyhow::anyhow!("connection refused").context("request failed"),
        ));
        let parsed: serde_json::Value = serde_json::from_str(&format_error_json(&chained)).unwrap();
        assert_eq!(parsed["error"]["kind"], "provider_error");
        assert_eq!(parsed["error"]["message"], "Transcription failed");
        assert_eq!(
            parsed["error"]["causes"],
            serde_json::json!(["request failed", "connection refused"])
        );
    }

    #[test]
    fn exit_code_preserves_0_1_2_3_conventions() {
        assert_eq!(
            exit_code(&anyhow::Error::new(ProcessingFailed(anyhow::anyhow!("x")))),
            ExitCode::from(3)
        );
        assert_eq!(
            exit_code(&anyhow::Error::new(InvalidArguments::usage("bad"))),
            ExitCode::from(2)
        );
        assert_eq!(
            exit_code(&anyhow::Error::new(InvalidArguments::new("bad param"))),
            ExitCode::from(1)
        );
        assert_eq!(exit_code(&anyhow::anyhow!("other")), ExitCode::FAILURE);
    }

    #[test]
    fn from_clap_strips_usage_and_help_footer() {
        use clap::{Arg, Command};

        let cmd = Command::new("ostt").arg(
            Arg::new("limit")
                .long("limit")
                .value_parser(clap::value_parser!(usize)),
        );

        let unknown = cmd
            .clone()
            .try_get_matches_from(["ostt", "--bogus"])
            .unwrap_err();
        let parsed = InvalidArguments::from_clap(&unknown);
        assert_eq!(parsed.exit_code, 2);
        assert!(!parsed.message.starts_with("error:"));
        assert!(!parsed.message.contains("Usage:"));
        assert!(!parsed.message.contains("For more information"));

        let bad_val = cmd
            .try_get_matches_from(["ostt", "--limit", "abc"])
            .unwrap_err();
        let parsed = InvalidArguments::from_clap(&bad_val);
        assert_eq!(parsed.exit_code, 2);
        assert!(parsed.message.contains("abc"), "got: {}", parsed.message);
        assert!(!parsed.message.contains("Usage:"));
        assert!(!parsed.message.contains("For more information"));
    }

    #[test]
    fn format_error_human_preserves_single_line_transcription_failed_message() {
        let err: anyhow::Error = ProviderError(anyhow::anyhow!("HTTP 401 unauthorized")).into();
        assert_eq!(
            format_error_human(&err),
            "Error: Transcription failed: HTTP 401 unauthorized"
        );
    }
}
