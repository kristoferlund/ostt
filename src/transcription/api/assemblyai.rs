//! AssemblyAI API implementation.
//!
//! Handles transcription requests to AssemblyAI's API using an upload→transcribe→poll pattern.
//! Unlike other providers that use a single synchronous request, AssemblyAI requires:
//! 1. Upload audio binary data to get an upload URL
//! 2. Submit a transcription request with the upload URL and options
//! 3. Poll for the completed transcript
//!
//! Performance optimizations based on AssemblyAI best practices:
//! - 3-second polling intervals (AssemblyAI recommended, not too aggressive)
//! - Exponential backoff retry for upload failures

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::TranscriptionConfig;
use crate::config::ModelOptionValue;
use crate::transcription::model::{ModelOptionKind, ModelOptionSchema, ModelOptionSpec, ModelSpec};
use indexmap::IndexMap;

pub(super) const MODELS: &[ModelSpec] = &[
    ModelSpec {
        provider_id: "assemblyai",
        model_id: "universal-3-5-pro",
        endpoint: "https://api.assemblyai.com/v2",
        display_name: "Universal 3.5 Pro (recommended)",
        description: "AssemblyAI's recommended file-transcription model with native code-switching and contextual prompting in 18 languages. Falls back to Universal 2 for other languages.",
        languages: &["Multilingual", "99 languages with Universal 2 fallback"],
    },
    ModelSpec {
        provider_id: "assemblyai",
        model_id: "universal-2",
        endpoint: "https://api.assemblyai.com/v2",
        display_name: "Universal 2 (99 languages)",
        description: "AssemblyAI's multilingual file-transcription model with keyterms prompting and broad language coverage.",
        languages: &["Multilingual", "99 languages"],
    },
];

const OPTIONS: &[ModelOptionSpec] = &[
    ModelOptionSpec {
        name: "boost_param",
        kind: ModelOptionKind::String,
    },
    ModelOptionSpec {
        name: "disfluencies",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "filter_profanity",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "format_text",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "language_detection",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "language_code",
        kind: ModelOptionKind::String,
    },
    ModelOptionSpec {
        name: "keyterms_prompt",
        kind: ModelOptionKind::StringList,
    },
    ModelOptionSpec {
        name: "punctuate",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "speaker_labels",
        kind: ModelOptionKind::Bool,
    },
    ModelOptionSpec {
        name: "speakers_expected",
        kind: ModelOptionKind::Integer,
    },
    ModelOptionSpec {
        name: "speech_threshold",
        kind: ModelOptionKind::Number,
    },
    ModelOptionSpec {
        name: "word_boost",
        kind: ModelOptionKind::StringList,
    },
    // Contextual prompting is specific to Universal 3.5 Pro.
    ModelOptionSpec {
        name: "prompt",
        kind: ModelOptionKind::String,
    },
    ModelOptionSpec {
        name: "temperature",
        kind: ModelOptionKind::Number,
    },
];

pub(super) fn option_schema(model_id: &str) -> Option<ModelOptionSchema> {
    match model_id {
        "universal-3-5-pro" => Some(ModelOptionSchema::new(OPTIONS)),
        "universal-2" => Some(ModelOptionSchema::new(&OPTIONS[..OPTIONS.len() - 2])),
        _ => None,
    }
}

pub(super) fn validate_options(
    full_model_id: &str,
    options: &IndexMap<String, ModelOptionValue>,
) -> anyhow::Result<()> {
    super::validate_number_range(full_model_id, options, "speech_threshold", 0.0..=1.0)?;
    super::validate_number_range(full_model_id, options, "temperature", 0.0..=1.0)?;

    if options.contains_key("prompt") && options.contains_key("keyterms_prompt") {
        anyhow::bail!(
            "Invalid params for '{}'. AssemblyAI does not allow 'prompt' and 'keyterms_prompt' together.",
            full_model_id
        );
    }

    Ok(())
}

/// Maximum number of poll attempts before timing out (5 minutes at 3-second intervals)
const MAX_POLL_ATTEMPTS: u32 = 100;

/// Polling interval in seconds (AssemblyAI recommends 3 seconds between polls)
const POLL_INTERVAL_SECS: u64 = 3;

/// Maximum retry attempts for transient upload errors
const MAX_UPLOAD_RETRIES: u32 = 3;

/// Initial retry delay for upload failures (doubles with each retry)
const INITIAL_RETRY_DELAY_MS: u64 = 1000;

/// Response from the upload endpoint
#[derive(Debug, Deserialize)]
struct UploadResponse {
    upload_url: String,
}

/// Options for language detection
#[derive(Debug, Serialize)]
struct LanguageDetectionOptionsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_languages: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_language: Option<String>,
}

/// Request body for the transcription endpoint
#[derive(Debug, Serialize)]
struct TranscriptRequest {
    audio_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    speech_models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disfluencies: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filter_profanity: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language_detection: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language_detection_options: Option<LanguageDetectionOptionsRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    punctuate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keyterms_prompt: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speaker_labels: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speakers_expected: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speech_threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    word_boost: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    boost_param: Option<String>,
}

/// Response from the transcription endpoint (both submit and poll)
#[derive(Debug, Deserialize)]
struct TranscriptResponse {
    id: String,
    status: String,
    text: Option<String>,
    error: Option<String>,
}

/// Transcribes an audio file using AssemblyAI's API.
///
/// Uses a three-step process: upload audio, submit transcription request, poll for result.
/// Polls at 3-second intervals with a maximum timeout of 5 minutes.
/// Implements retry logic with exponential backoff for upload failures.
pub(super) async fn transcribe(
    config: &TranscriptionConfig,
    audio_path: &Path,
) -> anyhow::Result<String> {
    let audio_data = super::client::read_audio_bytes(audio_path).await?;

    // Configure client with timeouts and no redirects
    let client = super::client::build_http_client(config.timeout_secs, Some(60))?;

    let base_url = &config.endpoint;

    // Step 1: Upload audio with retry logic for transient failures
    let upload_url = upload_with_retry(&client, base_url, &config.api_key, audio_data).await?;

    // Step 2: Submit transcription request
    // Build language_detection_options if any values are set
    let language_detection_options = None;

    let mut request = TranscriptRequest {
        audio_url: upload_url,
        speech_models: Some(if config.model_id == "universal-3-5-pro" {
            vec![config.model_id.clone(), "universal-2".into()]
        } else {
            vec![config.model_id.clone()]
        }),
        format_text: Some(config.option_bool("format_text").unwrap_or(true)),
        disfluencies: Some(config.option_bool("disfluencies").unwrap_or(false)),
        filter_profanity: Some(config.option_bool("filter_profanity").unwrap_or(false)),
        language_detection: Some(
            config
                .option_bool("language_detection")
                .unwrap_or_else(|| config.option_string("language_code").is_none()),
        ),
        language_detection_options,
        punctuate: Some(config.option_bool("punctuate").unwrap_or(true)),
        keyterms_prompt: config
            .option_string_list("keyterms_prompt")
            .map(ToOwned::to_owned),
        language_code: config
            .option_string("language_code")
            .map(ToString::to_string),
        prompt: config.option_string("prompt").map(ToString::to_string),
        speaker_labels: config.option_bool("speaker_labels"),
        speakers_expected: config.option_integer("speakers_expected"),
        speech_threshold: config.option_number("speech_threshold"),
        temperature: config.option_number("temperature"),
        word_boost: config
            .option_string_list("word_boost")
            .map(ToOwned::to_owned),
        boost_param: config.option_string("boost_param").map(ToString::to_string),
    };

    // AssemblyAI rejects `prompt` and `keyterms_prompt` together.
    if request.prompt.is_none() && request.keyterms_prompt.is_none() && !config.keywords.is_empty()
    {
        request.keyterms_prompt = Some(config.keywords.clone());
    }

    tracing::debug!("Submitting transcription request...");
    let submit_response = match client
        .post(format!("{base_url}/transcript"))
        .header("Authorization", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&request)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            let error_msg = if e.is_connect() {
                "Failed to connect to AssemblyAI API server. Check your internet connection."
                    .to_string()
            } else if e.is_timeout() {
                "Request to AssemblyAI timed out. The API server is not responding.".to_string()
            } else {
                format!("AssemblyAI network error: {}", e.without_url())
            };
            return Err(anyhow::anyhow!(error_msg));
        }
    };

    if !submit_response.status().is_success() {
        let status = submit_response.status();
        let error_body = submit_response
            .text()
            .await
            .unwrap_or_else(|_| "Unknown error".to_string());
        return Err(anyhow::anyhow!(format_error(status.as_u16(), &error_body)));
    }

    let transcript: TranscriptResponse = submit_response
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to parse AssemblyAI submit response: {e}"))?;

    let transcript_id = transcript.id;
    tracing::debug!("Transcription submitted, id: {transcript_id}");

    // Step 3: Poll for result with timeout
    // Poll at 3-second intervals (AssemblyAI recommended)
    let poll_url = format!("{base_url}/transcript/{transcript_id}");
    let mut attempts: u32 = 0;

    loop {
        attempts += 1;

        if attempts > MAX_POLL_ATTEMPTS {
            return Err(anyhow::anyhow!(
                "AssemblyAI transcription timed out after {} seconds. The audio may be too long or the API is experiencing delays.",
                MAX_POLL_ATTEMPTS as u64 * POLL_INTERVAL_SECS
            ));
        }

        let poll_response = match client
            .get(&poll_url)
            .header("Authorization", &config.api_key)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let error_msg = if e.is_connect() {
                    "Failed to connect to AssemblyAI API server while polling. Check your internet connection.".to_string()
                } else if e.is_timeout() {
                    "AssemblyAI poll request timed out. The API server is not responding."
                        .to_string()
                } else {
                    format!("AssemblyAI poll network error: {}", e.without_url())
                };
                return Err(anyhow::anyhow!(error_msg));
            }
        };

        if !poll_response.status().is_success() {
            let status = poll_response.status();
            let error_body = poll_response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(format_error(status.as_u16(), &error_body)));
        }

        let result: TranscriptResponse = poll_response
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse AssemblyAI poll response: {e}"))?;

        tracing::debug!(
            "Poll attempt {}/{}: status={}, id={}",
            attempts,
            MAX_POLL_ATTEMPTS,
            result.status,
            result.id
        );

        match result.status.as_str() {
            "completed" => {
                let text = result.text.ok_or_else(|| {
                    anyhow::anyhow!("AssemblyAI returned completed status but no transcript text")
                })?;
                let trimmed = text.trim().to_string();
                tracing::debug!("Transcription completed: {} chars", trimmed.len());
                return Ok(trimmed);
            }
            "error" => {
                let error = result
                    .error
                    .unwrap_or_else(|| "Unknown transcription error".to_string());
                return Err(anyhow::anyhow!("AssemblyAI transcription failed: {error}"));
            }
            _ => {
                // Still processing (queued, processing, etc.)
                tokio::time::sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
            }
        }
    }
}

/// Uploads audio to AssemblyAI with exponential backoff retry logic.
///
/// AssemblyAI recommends implementing retry logic for transient upload errors
/// that may occur due to temporary server issues.
async fn upload_with_retry(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    audio_data: Vec<u8>,
) -> anyhow::Result<String> {
    let mut retries = 0;
    let mut delay_ms = INITIAL_RETRY_DELAY_MS;

    loop {
        tracing::debug!(
            "Uploading audio to AssemblyAI (attempt {} of {})...",
            retries + 1,
            MAX_UPLOAD_RETRIES + 1
        );

        match try_upload(client, base_url, api_key, &audio_data).await {
            Ok(upload_url) => return Ok(upload_url),
            Err(UploadAttemptError::NonRetryable(err)) => return Err(err),
            Err(UploadAttemptError::Retryable(e)) => {
                retries += 1;
                if retries > MAX_UPLOAD_RETRIES {
                    return Err(anyhow::anyhow!(
                        "Failed to upload audio after {} attempts: {}",
                        MAX_UPLOAD_RETRIES + 1,
                        e
                    ));
                }

                tracing::warn!(
                    "Upload attempt {} failed: {}. Retrying in {}ms...",
                    retries,
                    e,
                    delay_ms
                );
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms *= 2; // Exponential backoff
            }
        }
    }
}

enum UploadAttemptError {
    Retryable(anyhow::Error),
    NonRetryable(anyhow::Error),
}

/// Attempts a single upload request to AssemblyAI.
async fn try_upload(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    audio_data: &[u8],
) -> Result<String, UploadAttemptError> {
    let upload_response = client
        .post(format!("{base_url}/upload"))
        .header("Authorization", api_key)
        .header("Content-Type", "application/octet-stream")
        .body(audio_data.to_vec())
        .send()
        .await
        .map_err(|e| {
            let err = if e.is_connect() {
                anyhow::anyhow!(
                    "Failed to connect to AssemblyAI API server. Check your internet connection."
                )
            } else if e.is_timeout() {
                anyhow::anyhow!(
                    "Request to AssemblyAI timed out. The API server is not responding."
                )
            } else {
                anyhow::anyhow!("AssemblyAI network error: {}", e.without_url())
            };
            UploadAttemptError::Retryable(err)
        })?;

    if !upload_response.status().is_success() {
        let status = upload_response.status();
        let error_body = upload_response
            .text()
            .await
            .unwrap_or_else(|_| "Unknown error".to_string());
        let err = anyhow::anyhow!(format_error(status.as_u16(), &error_body));
        let code = status.as_u16();
        if code == 429 || code >= 500 {
            return Err(UploadAttemptError::Retryable(err));
        }
        return Err(UploadAttemptError::NonRetryable(err));
    }

    let upload: UploadResponse = upload_response.json().await.map_err(|e| {
        UploadAttemptError::NonRetryable(anyhow::anyhow!(
            "Failed to parse AssemblyAI upload response: {e}"
        ))
    })?;

    tracing::debug!("Audio uploaded successfully");
    Ok(upload.upload_url)
}

/// Formats HTTP error codes into human-readable messages.
fn format_error(status: u16, error_body: &str) -> String {
    tracing::error!("AssemblyAI API error (status {status}): {error_body}");
    match status {
        401 => "AssemblyAI API key is invalid or expired. Please run 'ostt auth' to update your API key.".to_string(),
        403 => "You don't have permission to use AssemblyAI's API. Check your API key and account status.".to_string(),
        429 => "Too many requests to AssemblyAI. You've hit the API rate limit. Please wait and try again.".to_string(),
        500 | 502 | 503 | 504 => "AssemblyAI API server is experiencing issues. Please try again later.".to_string(),
        _ => format!("AssemblyAI API error (status {status}): {error_body}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::api::test_support::mock_server;
    use crate::transcription::provider::TranscriptionProvider;

    #[tokio::test]
    async fn model_choice_preserves_language_coverage_and_explicit_language() {
        for model in ["universal-3-5-pro", "universal-2"] {
            let mut server = mock_server(
                TranscriptionProvider::AssemblyAI,
                model,
                &[
                    (200, r#"{"upload_url":"https://fixture.invalid/audio"}"#),
                    (200, r#"{"id":"fixture","status":"queued"}"#),
                    (
                        200,
                        r#"{"id":"fixture","status":"completed","text":" Hej! "}"#,
                    ),
                ],
            )
            .await;
            server.config.keywords = vec!["OSTT".into()];
            server.config.params.insert(
                "language_code".into(),
                ModelOptionValue::String("sv".into()),
            );
            assert_eq!(
                transcribe(&server.config, &server.audio_path)
                    .await
                    .unwrap(),
                "Hej!"
            );
            let requests = (&mut server.task).await.unwrap();
            assert!(requests[0].starts_with("POST /upload HTTP/1.1\r\n"));
            assert!(requests[2].starts_with("GET /transcript/fixture HTTP/1.1\r\n"));
            let body: serde_json::Value =
                serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
            let expected = if model == "universal-3-5-pro" {
                vec![model, "universal-2"]
            } else {
                vec![model]
            };
            assert_eq!(body["speech_models"], serde_json::json!(expected));
            assert_eq!(body["language_detection"], false);
            assert_eq!(body["language_code"], "sv");
            assert_eq!(body["keyterms_prompt"], serde_json::json!(["OSTT"]));
        }
    }
}
