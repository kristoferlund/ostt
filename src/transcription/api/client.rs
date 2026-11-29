//! Shared HTTP client, audio upload, and error-mapping helpers for cloud
//! transcription providers.

use std::path::Path;
use std::time::Duration;

use reqwest::multipart::Part;
use reqwest::{Client, RequestBuilder, Response};

/// Default per-request timeout for synchronous cloud transcription providers.
pub(super) const DEFAULT_CLOUD_TIMEOUT_SECS: u64 = 180;
/// Connect timeout shared by all cloud transcription requests.
const CONNECT_TIMEOUT_SECS: u64 = 10;

/// Builds a `reqwest::Client` with redirects disabled (so custom auth headers
/// such as `xi-api-key` and private audio payloads are never forwarded across
/// redirects) and explicit connect + request timeouts.
pub(super) fn build_http_client(
    timeout_secs: Option<u64>,
    default_timeout_secs: u64,
) -> anyhow::Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(
            timeout_secs.unwrap_or(default_timeout_secs),
        ))
        .build()
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))
}

/// Infers a MIME type from the audio file extension instead of hardcoding `audio/mpeg`.
pub(super) fn upload_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3" | "mpga") => "audio/mpeg",
        Some("mp4") => "video/mp4",
        Some("mpeg") => "video/mpeg",
        Some("m4a") => "audio/mp4",
        Some("wav") => "audio/wav",
        Some("ogg" | "oga" | "opus") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("webm") => "audio/webm",
        Some("aac") => "audio/aac",
        _ => "application/octet-stream",
    }
}

/// Reads an audio file asynchronously so large files never block Tokio worker threads.
pub(super) async fn read_audio_bytes(audio_path: &Path) -> anyhow::Result<Vec<u8>> {
    tokio::fs::read(audio_path)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read audio file: {e}"))
}

/// Reads an audio file and constructs a multipart file `Part` with inferred MIME type.
pub(super) async fn read_audio_part(audio_path: &Path) -> anyhow::Result<Part> {
    let audio_data = read_audio_bytes(audio_path).await?;
    let file_name = audio_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    Part::bytes(audio_data)
        .file_name(file_name)
        .mime_str(upload_mime_type(audio_path))
        .map_err(|e| anyhow::anyhow!("Failed to create file part for upload: {e}"))
}

/// Sends a cloud provider request and maps transport errors consistently.
pub(super) async fn send_request(
    provider_name: &str,
    request: RequestBuilder,
) -> anyhow::Result<Response> {
    request.send().await.map_err(|e| {
        if e.is_connect() {
            anyhow::anyhow!(
                "Failed to connect to {provider_name} API server. Check your internet connection."
            )
        } else if e.is_timeout() {
            anyhow::anyhow!(
                "Request to {provider_name} timed out. The API server is not responding."
            )
        } else if e.to_string().contains("builder") {
            anyhow::anyhow!(
                "Failed to build {provider_name} API request: {e}. This may be a configuration error."
            )
        } else {
            anyhow::anyhow!("{provider_name} network error: {e}")
        }
    })
}

/// Checks for HTTP success and converts non-2xx responses into actionable messages.
pub(super) async fn ensure_success(
    provider_name: &str,
    response: Response,
) -> anyhow::Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }

    let status = response.status();
    let error_body = response
        .text()
        .await
        .unwrap_or_else(|_| "Unknown error".to_string());

    let message = match status.as_u16() {
        401 => format!(
            "{provider_name} API key is invalid or expired. Please run 'ostt auth' to update your API key."
        ),
        403 => format!(
            "You don't have permission to use {provider_name}'s API. Check your API key and account status."
        ),
        422 => format!("{provider_name} API validation error: {error_body}"),
        429 => format!(
            "Too many requests to {provider_name}. You've hit the API rate limit. Please wait and try again."
        ),
        500 | 502 | 503 | 504 => {
            format!("{provider_name} API server is experiencing issues. Please try again later.")
        }
        _ => format!("{provider_name} API error (status {status}): {error_body}"),
    };

    Err(anyhow::anyhow!(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_mime_type_maps_common_audio_extensions() {
        assert_eq!(upload_mime_type(Path::new("clip.mp3")), "audio/mpeg");
        assert_eq!(upload_mime_type(Path::new("clip.wav")), "audio/wav");
        assert_eq!(upload_mime_type(Path::new("clip.ogg")), "audio/ogg");
        assert_eq!(upload_mime_type(Path::new("clip.opus")), "audio/ogg");
        assert_eq!(upload_mime_type(Path::new("clip.flac")), "audio/flac");
        assert_eq!(upload_mime_type(Path::new("clip.m4a")), "audio/mp4");
        assert_eq!(
            upload_mime_type(Path::new("clip.unknown")),
            "application/octet-stream"
        );
    }
}
