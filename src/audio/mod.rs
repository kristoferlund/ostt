//! Audio decoding, resampling and encoding built into OSTT.
//!
//! OSTT reads common audio formats and writes WAV, FLAC and Ogg Opus itself,
//! so it does not need ffmpeg. ffmpeg stays an optional fallback for inputs
//! these decoders do not read and for recording formats only it encodes.

pub(crate) mod decode;
pub(crate) mod encode;
pub(crate) mod output_format;
pub(crate) mod resample;

use std::path::Path;

pub(crate) use decode::DecodeError;
use output_format::{NativeCodec, NativeFormat};

/// Encodes mono 16-bit `samples` recorded at `input_rate` to `path`.
pub(crate) fn encode_native(
    path: &Path,
    samples: &[i16],
    input_rate: u32,
    format: &NativeFormat,
) -> anyhow::Result<()> {
    let rate = format.encode_rate(input_rate);
    let resampled;
    let samples = if rate == input_rate {
        samples
    } else {
        let input: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32_768.0).collect();
        resampled = resample::resample_mono(&input, input_rate, rate)?
            .into_iter()
            .map(decode::to_i16)
            .collect::<Vec<_>>();
        &resampled
    };
    match format.codec {
        NativeCodec::Wav => encode::write_wav(path, samples, rate),
        NativeCodec::Flac => encode::write_flac(path, samples, rate),
        NativeCodec::OggOpus => encode::write_ogg_opus(path, samples, rate, format.bitrate),
    }
}

/// Decodes `input` to a 16-bit mono WAV at `sample_rate`.
pub(crate) fn decode_to_wav(
    input: &Path,
    output: &Path,
    sample_rate: u32,
) -> Result<(), DecodeError> {
    let samples = decode::decode_file_to_mono(input, sample_rate)?;
    if samples.is_empty() {
        return Err(DecodeError::Failed(anyhow::anyhow!(
            "Audio file {} contains no audio",
            input.display()
        )));
    }
    encode::write_wav(output, &samples, sample_rate)?;
    Ok(())
}
