//! File transcription over Berget's realtime API, using one manually committed turn.

use std::{path::Path, time::Duration};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error, Message};

use super::TranscriptionConfig;
use crate::transcription::model::{ModelOptionKind, ModelOptionSchema, ModelOptionSpec};

pub(super) fn option_schema() -> ModelOptionSchema {
    ModelOptionSchema::new(&[
        ModelOptionSpec {
            name: "language",
            kind: ModelOptionKind::String,
        },
        ModelOptionSpec {
            name: "chunk_seconds",
            kind: ModelOptionKind::Number,
        },
    ])
}

pub(super) async fn transcribe(
    config: &TranscriptionConfig,
    audio_path: &Path,
) -> anyhow::Result<String> {
    let total_timeout = Duration::from_secs(config.timeout_secs.unwrap_or(120));
    let deadline = tokio::time::Instant::now() + total_timeout;

    let pcm = tokio::time::timeout_at(deadline, decode_pcm_24k(audio_path))
        .await
        .context("Timed out decoding audio for Berget realtime")??;
    if pcm.is_empty() {
        bail!("Audio file contains no samples");
    }

    let mut request = config.endpoint.as_str().into_client_request()?;
    let mut authorization = format!("Bearer {}", config.api_key)
        .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()?;
    authorization.set_sensitive(true);
    request.headers_mut().insert("Authorization", authorization);
    let (mut socket, _) =
        tokio::time::timeout_at(deadline, tokio_tungstenite::connect_async(request))
            .await
            .context("Berget realtime connection timed out")?
            .context("Failed to connect to Berget realtime API")?;
    tokio::time::timeout_at(
        deadline,
        socket.send(Message::Text(
            json!({
                "type": "session.update",
                "session": { "type": "transcription", "audio": { "input": {
                    "format": { "type": "audio/pcm", "rate": 24000 },
                    "transcription": {
                        "model": config.model_id,
                        "languages": [config.option_string("language").unwrap_or("sv")],
                        "chunk_seconds": config.option_number("chunk_seconds").unwrap_or(3.0)
                    },
                    "turn_detection": null
                }}}
            })
            .to_string()
            .into(),
        )),
    )
    .await
    .context("Berget realtime session setup timed out")??;
    loop {
        let event = next_event_until(&mut socket, deadline, None).await?;
        if event["type"] == "session.updated" {
            break;
        }
    }

    let (mut sender, mut receiver) = socket.split();
    let (pong_tx, mut pong_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let upload = async {
        // 200 ms of PCM16 per message. Read responses concurrently to avoid backpressure,
        // and flush any server Ping frames as Pongs while waiting for the final transcript.
        for chunk in pcm.chunks(9600) {
            while let Ok(payload) = pong_rx.try_recv() {
                sender.send(Message::Pong(payload.into())).await?;
            }
            sender
                .send(Message::Text(
                    json!({
                        "type": "input_audio_buffer.append", "audio": STANDARD.encode(chunk)
                    })
                    .to_string()
                    .into(),
                ))
                .await?;
        }
        sender
            .send(Message::Text(
                json!({"type": "input_audio_buffer.commit"})
                    .to_string()
                    .into(),
            ))
            .await?;
        // Keep flushing server Pongs until the receiver finishes and drops pong_tx.
        while let Some(payload) = pong_rx.recv().await {
            sender.send(Message::Pong(payload.into())).await?;
        }
        Ok::<_, anyhow::Error>(())
    };

    let receive = async {
        let result = final_transcript_until(&mut receiver, deadline, Some(&pong_tx)).await;
        drop(pong_tx);
        result
    };

    let (upload_res, recv_res) = tokio::join!(
        async {
            tokio::time::timeout_at(deadline, upload)
                .await
                .context("Berget realtime upload timed out")?
        },
        receive
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), sender.close()).await;
    // Prefer the server's descriptive error event over a write-side broken pipe.
    let transcript = recv_res?;
    upload_res?;
    Ok(transcript)
}

async fn next_event_until(
    stream: &mut (impl Stream<Item = Result<Message, Error>> + Unpin),
    deadline: tokio::time::Instant,
    pong_tx: Option<&tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
) -> anyhow::Result<Value> {
    tokio::time::timeout_at(deadline, async {
        while let Some(message) = stream.next().await {
            match message? {
                Message::Text(text) => {
                    let event: Value =
                        serde_json::from_str(&text).context("Invalid Berget realtime response")?;
                    if event["type"] == "error"
                        || event["type"] == "conversation.item.input_audio_transcription.failed"
                    {
                        bail!("Berget realtime transcription failed: {}", event["error"]);
                    }
                    return Ok(event);
                }
                Message::Ping(payload) => {
                    if let Some(tx) = pong_tx {
                        let _ = tx.send(payload.to_vec());
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        bail!("Berget realtime connection closed before transcription completed")
    })
    .await
    .context("Berget realtime response timed out")?
}

async fn final_transcript_until(
    stream: &mut (impl Stream<Item = Result<Message, Error>> + Unpin),
    deadline: tokio::time::Instant,
    pong_tx: Option<&tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
) -> anyhow::Result<String> {
    loop {
        let event = next_event_until(stream, deadline, pong_tx).await?;
        if event["type"] == "conversation.item.input_audio_transcription.completed" {
            return Ok(event["transcript"]
                .as_str()
                .context("Berget realtime response is missing transcript")?
                .trim()
                .to_string());
        }
    }
}

/// Berget's realtime API takes 24 kHz mono 16-bit PCM.
const REALTIME_SAMPLE_RATE: u32 = 24_000;

/// Decodes `audio_path` to the little-endian PCM bytes the realtime API takes,
/// with OSTT's own decoders, or with ffmpeg for a format they do not read.
async fn decode_pcm_24k(audio_path: &Path) -> anyhow::Result<Vec<u8>> {
    let path = audio_path.to_path_buf();
    let decoded = tokio::task::spawn_blocking(move || {
        crate::audio::decode::decode_file_to_mono(&path, REALTIME_SAMPLE_RATE)
    })
    .await
    .context("Failed to decode audio for Berget realtime")?;
    let err = match decoded {
        Ok(samples) => {
            return Ok(samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect());
        }
        Err(err) => err,
    };
    let Ok(ffmpeg) = crate::recording::find_ffmpeg() else {
        return Err(err.without_ffmpeg(audio_path, "Berget realtime"));
    };
    tracing::info!(
        "OSTT could not read {} itself ({err}); decoding it with ffmpeg",
        audio_path.display()
    );
    let output = tokio::process::Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(audio_path)
        .args(["-vn", "-f", "s16le", "-ac", "1", "-ar", "24000", "pipe:1"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("Failed to decode audio for Berget realtime")?;
    if !output.status.success() {
        bail!(
            "Failed to decode audio for Berget realtime: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output.stdout)
}

#[cfg(test)]
async fn final_transcript(
    stream: &mut (impl Stream<Item = Result<Message, Error>> + Unpin),
    timeout: Duration,
) -> anyhow::Result<String> {
    final_transcript_until(stream, tokio::time::Instant::now() + timeout, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(values: Vec<Value>) -> impl Stream<Item = Result<Message, Error>> + Unpin {
        futures_util::stream::iter(
            values
                .into_iter()
                .map(|v| Ok(Message::Text(v.to_string().into()))),
        )
    }

    #[tokio::test]
    async fn returns_authoritative_final_text_without_duplicating_deltas() {
        let mut stream = events(vec![
            json!({"type":"conversation.item.input_audio_transcription.delta", "delta":"Hej"}),
            json!({"type":"conversation.item.input_audio_transcription.completed", "transcript":" Hej Sverige! "}),
        ]);
        assert_eq!(
            final_transcript(&mut stream, Duration::from_secs(1))
                .await
                .unwrap(),
            "Hej Sverige!"
        );
    }

    #[tokio::test]
    async fn partial_transcripts_are_not_success_on_failure_or_disconnect() {
        for ending in [
            None,
            Some(json!({"type":"error", "error":{"message":"bad model"}})),
            Some(
                json!({"type":"conversation.item.input_audio_transcription.failed", "error":{"message":"inference failed"}}),
            ),
        ] {
            let mut values = vec![
                json!({"type":"conversation.item.input_audio_transcription.delta", "delta":"Hej"}),
            ];
            values.extend(ending);
            assert!(
                final_transcript(&mut events(values), Duration::from_secs(1))
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    fn rejects_whisper_tuning_for_pianissimo() {
        for name in ["prompt", "hotwords", "temperature", "diarize"] {
            assert!(super::super::berget::option_schema("klang/pianissimo")
                .unwrap()
                .option(name)
                .is_none());
            let params = indexmap::IndexMap::from([(
                name.to_string(),
                crate::config::ModelOptionValue::String("test".into()),
            )]);
            assert!(crate::config::file::validate_params_for_model(
                "berget",
                "klang/pianissimo",
                &params
            )
            .is_err());
        }
    }

    #[test]
    fn chunk_duration_must_be_positive_and_finite() {
        for (value, valid) in [
            (3.0, true),
            (0.5, true),
            (0.0, false),
            (-1.0, false),
            (f64::NAN, false),
            (f64::INFINITY, false),
        ] {
            let params = indexmap::IndexMap::from([(
                "chunk_seconds".into(),
                crate::config::ModelOptionValue::Number(value),
            )]);
            assert_eq!(
                crate::config::file::validate_params_for_model(
                    "berget",
                    "klang/pianissimo",
                    &params
                )
                .is_ok(),
                valid
            );
        }
    }
}
