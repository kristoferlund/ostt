//! Reads audio files into mono PCM without ffmpeg.
//!
//! Containers: WAV, AIFF, CAF, MP3, FLAC, Ogg, MP4/M4A/MOV, Matroska/WebM
//! and ADTS. Codecs: PCM, ADPCM, MP1/2/3, AAC-LC, ALAC, FLAC, Vorbis and
//! Opus (through libopus).

use std::fs::File;
use std::path::Path;

use anyhow::{anyhow, Context};
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;

use super::resample::MonoResampler;

/// Why an audio file could not be decoded.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DecodeError {
    /// A container or codec OSTT does not read itself. ffmpeg may.
    #[error("{0}")]
    Unsupported(String),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

impl DecodeError {
    /// The error to report when there is no ffmpeg to try instead.
    pub(crate) fn without_ffmpeg(self, input: &Path, purpose: &str) -> anyhow::Error {
        match self {
            Self::Unsupported(reason) => anyhow!(
                "OSTT cannot read {} for {purpose}: {reason}. Convert it to WAV, MP3, M4A, FLAC, Ogg or WebM, or install ffmpeg, which OSTT then uses for other formats.",
                input.display()
            ),
            Self::Failed(err) => {
                err.context(format!("Failed to read {} for {purpose}", input.display()))
            }
        }
    }
}

/// Opus decodes at 48 kHz; a packet holds at most 120 ms.
const OPUS_RATE: u32 = 48_000;
const OPUS_MAX_FRAMES: usize = 5_760;

/// Decodes the first audio track of `path` to mono 16-bit PCM at `sample_rate`.
///
/// Channels are averaged. A damaged packet is skipped, as ffmpeg does, and a
/// file cut off mid-packet keeps the audio before the cut.
pub(crate) fn decode_file_to_mono(path: &Path, sample_rate: u32) -> Result<Vec<i16>, DecodeError> {
    let file = File::open(path)
        .with_context(|| format!("Failed to open audio file {}", path.display()))?;
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(extension);
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| match err {
            // Readers find no stream they know, such as Speex in Ogg, and
            // read to the end.
            SymphoniaError::IoError(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                DecodeError::Unsupported("no audio stream OSTT can decode".to_string())
            }
            SymphoniaError::IoError(err) => DecodeError::Failed(anyhow!(
                "Failed to read audio file {}: {err}",
                path.display()
            )),
            _ => {
                tracing::debug!("No audio reader for {}: {err}", path.display());
                DecodeError::Unsupported("unrecognized audio format".to_string())
            }
        })?;
    decode_track(format.as_mut(), sample_rate)
}

fn decode_track(format: &mut dyn FormatReader, sample_rate: u32) -> Result<Vec<i16>, DecodeError> {
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| DecodeError::Unsupported("no audio track".to_string()))?;
    let track_id = track.id;
    // Opus' pre-skip, which Symphonia leaves to the decoder.
    let delay = track.delay.unwrap_or(0) as usize;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .cloned()
        .ok_or_else(|| DecodeError::Unsupported("unknown audio codec".to_string()))?;
    let mut decoder = TrackDecoder::new(&params, delay)?;
    let mut output = Mono::new(sample_rate);

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            // A truncated file: keep what was read.
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                tracing::warn!("Audio file ends mid-packet; using the audio before the cut");
                break;
            }
            // The stream changes its tracks part way (a chained Ogg file).
            Err(SymphoniaError::ResetRequired) => {
                tracing::warn!("Audio stream changes format part way; using the first part");
                break;
            }
            Err(err) => {
                return Err(DecodeError::Failed(anyhow!("Failed to read audio: {err}")));
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        decoder.decode(&packet, &mut output)?;
    }

    output.finish()
}

enum TrackDecoder {
    Symphonia(Box<dyn AudioDecoder>, Vec<f32>),
    Opus {
        decoder: opus::Decoder,
        channels: usize,
        buffer: Vec<f32>,
        /// Encoder delay frames still to drop at the start.
        skip: usize,
    },
}

impl TrackDecoder {
    fn new(params: &AudioCodecParameters, delay: usize) -> Result<Self, DecodeError> {
        if params.codec == CODEC_ID_OPUS {
            let channels = params
                .channels
                .as_ref()
                .map_or(1, |channels| channels.count());
            let layout = match channels {
                1 => opus::Channels::Mono,
                2 => opus::Channels::Stereo,
                // Surround Opus needs libopus' multistream decoder.
                n => {
                    return Err(DecodeError::Unsupported(format!(
                        "Opus audio with {n} channels"
                    )))
                }
            };
            let decoder = opus::Decoder::new(OPUS_RATE, layout)
                .map_err(|err| anyhow!("Failed to set up the Opus decoder: {err}"))?;
            return Ok(Self::Opus {
                decoder,
                channels,
                buffer: vec![0.0; OPUS_MAX_FRAMES * channels],
                skip: delay,
            });
        }
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(|err| DecodeError::Unsupported(format!("unsupported audio codec ({err})")))?;
        Ok(Self::Symphonia(decoder, Vec::new()))
    }

    fn decode(&mut self, packet: &Packet, output: &mut Mono) -> Result<(), DecodeError> {
        match self {
            Self::Symphonia(decoder, interleaved) => {
                let buffer = match decoder.decode(packet) {
                    Ok(buffer) => buffer,
                    Err(SymphoniaError::DecodeError(err)) => {
                        tracing::warn!("Skipping a damaged audio packet: {err}");
                        return Ok(());
                    }
                    Err(err) => {
                        return Err(DecodeError::Failed(anyhow!(
                            "Failed to decode audio: {err}"
                        )))
                    }
                };
                let channels = buffer.spec().channels().count().max(1);
                let rate = buffer.spec().rate();
                buffer.copy_to_vec_interleaved(interleaved);
                output.push(interleaved, channels, rate)
            }
            Self::Opus {
                decoder,
                channels,
                buffer,
                skip,
            } => {
                let frames = match decoder.decode_float(&packet.data, buffer, false) {
                    Ok(frames) => frames,
                    Err(err) => {
                        tracing::warn!("Skipping a damaged Opus packet: {err}");
                        return Ok(());
                    }
                };
                // Drop the encoder delay, which the container gives either
                // per packet or once for the track, and the end padding.
                let trim_start = packet.trim_start.get() as usize;
                let start = if trim_start > 0 {
                    *skip = 0;
                    trim_start.min(frames)
                } else {
                    let start = (*skip).min(frames);
                    *skip -= start;
                    start
                };
                let end = frames
                    .saturating_sub(packet.trim_end.get() as usize)
                    .max(start);
                output.push(
                    &buffer[start * *channels..end * *channels],
                    *channels,
                    OPUS_RATE,
                )
            }
        }
    }
}

/// Downmixes decoded audio and resamples it to the output rate.
struct Mono {
    sample_rate: u32,
    resampler: Option<(u32, MonoResampler)>,
    mono: Vec<f32>,
    resampled: Vec<f32>,
    output: Vec<i16>,
}

impl Mono {
    fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            resampler: None,
            mono: Vec::new(),
            resampled: Vec::new(),
            output: Vec::new(),
        }
    }

    fn push(&mut self, interleaved: &[f32], channels: usize, rate: u32) -> Result<(), DecodeError> {
        if interleaved.is_empty() {
            return Ok(());
        }
        let resampler = match &mut self.resampler {
            Some((source_rate, resampler)) => {
                if *source_rate != rate {
                    return Err(DecodeError::Unsupported(format!(
                        "sample rate changes part way, from {source_rate} Hz to {rate} Hz"
                    )));
                }
                resampler
            }
            None => {
                let resampler = MonoResampler::new(rate, self.sample_rate)?;
                &mut self.resampler.insert((rate, resampler)).1
            }
        };
        self.mono.clear();
        self.mono.extend(
            interleaved
                .chunks_exact(channels)
                .map(|frame| frame.iter().sum::<f32>() / channels as f32),
        );
        resampler.push(&self.mono, &mut self.resampled)?;
        self.drain_resampled();
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<i16>, DecodeError> {
        if let Some((_, resampler)) = self.resampler.take() {
            resampler.finish(&mut self.resampled)?;
            self.drain_resampled();
        }
        Ok(self.output)
    }

    /// Stores resampled audio as 16-bit, half the memory of `f32`.
    fn drain_resampled(&mut self) {
        self.output.extend(self.resampled.drain(..).map(to_i16));
    }
}

pub(crate) fn to_i16(sample: f32) -> i16 {
    (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/audio")
            .join(name)
    }

    /// Frequency of a clean tone, from its rising zero crossings.
    fn frequency(samples: &[i16], rate: u32) -> f32 {
        let crossings = samples
            .windows(2)
            .filter(|pair| pair[0] < 0 && pair[1] >= 0)
            .count();
        crossings as f32 * rate as f32 / samples.len() as f32
    }

    /// Each fixture is one second of a 440 Hz tone at 1/16 scale (ffmpeg's
    /// `sine` source at 1/8, halved): stereo at 44.1 kHz, except ALAC at
    /// 16 kHz and AIFF and CAF at 8 kHz.
    #[test]
    fn reads_common_formats_as_mono_16_khz() {
        for name in [
            "tone.mp3",
            "tone.m4a",
            "tone-alac.m4a",
            "tone.ogg",
            "tone.webm",
            "tone.aiff",
            "tone.caf",
        ] {
            let samples = decode_file_to_mono(&fixture(name), 16_000)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            // Lossy codecs add up to a frame of encoder delay or padding.
            let duration_ms = samples.len() as f32 / 16.0;
            assert!(
                (990.0..1_080.0).contains(&duration_ms),
                "{name}: {duration_ms} ms"
            );
            let body = &samples[1_600..14_400];
            let hz = frequency(body, 16_000);
            assert!((hz - 440.0).abs() < 3.0, "{name}: {hz} Hz");
            let peak = body.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!(
                (1_800..2_300).contains(&peak),
                "{name}: peak {peak}, expected about 2048"
            );
        }
    }

    #[test]
    fn unknown_formats_are_unsupported_so_ffmpeg_can_try() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "not audio at all, just some text").unwrap();
        assert!(matches!(
            decode_file_to_mono(&path, 16_000),
            Err(DecodeError::Unsupported(_))
        ));
    }

    #[test]
    fn a_missing_file_fails_without_asking_ffmpeg() {
        let error = decode_file_to_mono(Path::new("/nonexistent/clip.mp3"), 16_000).unwrap_err();
        assert!(matches!(error, DecodeError::Failed(_)), "{error:?}");
    }

    #[test]
    fn a_truncated_file_keeps_the_audio_before_the_cut() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = std::fs::read(fixture("tone.mp3")).unwrap();
        let path = dir.path().join("cut.mp3");
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        let samples = decode_file_to_mono(&path, 16_000).unwrap();
        assert!(
            (6_000..10_000).contains(&samples.len()),
            "{}",
            samples.len()
        );
    }
}
