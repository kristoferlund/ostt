//! Writes mono 16-bit audio as WAV, FLAC or Ogg Opus without ffmpeg.

use std::io::Write;
use std::path::Path;

use anyhow::{anyhow, Context};

/// Sample rates Opus encodes at.
pub(crate) const OPUS_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

/// Opus frames of 20 ms, the usual size for speech.
const OPUS_FRAME_MS: u32 = 20;
/// The Ogg Opus granule clock runs at 48 kHz whatever the input rate.
const OGG_OPUS_GRANULE_RATE: u64 = 48_000;
/// Large enough for any Opus packet (RFC 6716 caps one at 1275 bytes per frame).
const OPUS_MAX_PACKET: usize = 4_000;

pub(crate) fn write_wav(path: &Path, samples: &[i16], sample_rate: u32) -> anyhow::Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("Failed to create {}", path.display()))?;
    let mut samples_writer = writer.get_i16_writer(samples.len() as u32);
    for &sample in samples {
        samples_writer.write_sample(sample);
    }
    samples_writer
        .flush()
        .context("Failed to write WAV audio")?;
    writer.finalize().context("Failed to finish WAV audio")?;
    Ok(())
}

pub(crate) fn write_flac(path: &Path, samples: &[i16], sample_rate: u32) -> anyhow::Result<()> {
    use flacenc::component::BitRepr;
    use flacenc::error::Verify;

    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, err)| anyhow!("Invalid FLAC encoder settings: {err:?}"))?;
    let samples: Vec<i32> = samples.iter().map(|&sample| i32::from(sample)).collect();
    let source = flacenc::source::MemSource::from_samples(&samples, 1, 16, sample_rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|err| anyhow!("Failed to encode FLAC audio: {err:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|err| anyhow!("Failed to encode FLAC audio: {err:?}"))?;
    let mut bytes = sink.as_slice().to_vec();
    fix_min_block_size(&mut bytes);
    std::fs::write(path, bytes).with_context(|| format!("Failed to write {}", path.display()))
}

/// Sets STREAMINFO's minimum block size to the maximum.
///
/// flacenc counts the shorter last block as the minimum, but the format
/// excludes the last block (RFC 9639 section 8.2), and decoders such as
/// Symphonia then misread the stream. Every block but the last has the
/// same size here, so the minimum equals the maximum.
fn fix_min_block_size(flac: &mut [u8]) {
    // "fLaC", a 4-byte metadata block header, then STREAMINFO: minimum
    // block size (2 bytes), maximum block size (2 bytes), ...
    if flac.len() >= 12 && &flac[..4] == b"fLaC" && flac[4] & 0x7f == 0 {
        let (min, max) = flac[8..12].split_at_mut(2);
        min.copy_from_slice(max);
    }
}

/// Writes Ogg Opus (RFC 7845), the format of `.ogg`/`.opus` voice files.
///
/// `sample_rate` must be one of [`OPUS_RATES`]; `bitrate` is in bits per second.
pub(crate) fn write_ogg_opus(
    path: &Path,
    samples: &[i16],
    sample_rate: u32,
    bitrate: u32,
) -> anyhow::Result<()> {
    let file = std::fs::File::create(path)
        .with_context(|| format!("Failed to create {}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    encode_ogg_opus(&mut writer, samples, sample_rate, bitrate)?;
    writer
        .flush()
        .with_context(|| format!("Failed to write {}", path.display()))
}

fn encode_ogg_opus<W: Write>(
    writer: W,
    samples: &[i16],
    sample_rate: u32,
    bitrate: u32,
) -> anyhow::Result<()> {
    if !OPUS_RATES.contains(&sample_rate) {
        return Err(anyhow!("Opus cannot encode at {sample_rate} Hz"));
    }
    let mut encoder =
        opus::Encoder::new(sample_rate, opus::Channels::Mono, opus::Application::Voip)
            .map_err(|err| anyhow!("Failed to set up the Opus encoder: {err}"))?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(bitrate as i32))
        .map_err(|err| anyhow!("Opus cannot encode at {bitrate} bit/s: {err}"))?;
    let lookahead = encoder
        .get_lookahead()
        .map_err(|err| anyhow!("Failed to read the Opus encoder delay: {err}"))?
        as u64;

    let to_granule = |frames: u64| frames * OGG_OPUS_GRANULE_RATE / u64::from(sample_rate);
    // Players drop this many 48 kHz samples: the encoder's delay.
    let pre_skip = to_granule(lookahead);
    let frame_len = (sample_rate * OPUS_FRAME_MS / 1_000) as usize;
    // Encode the delay's worth of silence past the end, so the last real
    // samples come out of the encoder.
    let padded_len = samples.len() + lookahead as usize;
    let packets = padded_len.div_ceil(frame_len).max(1);
    let end_granule = pre_skip + to_granule(samples.len() as u64);

    let serial = stream_serial();
    let mut ogg = ogg::PacketWriter::new(writer);
    ogg.write_packet(
        opus_head(pre_skip as u16, sample_rate),
        serial,
        ogg::PacketWriteEndInfo::EndPage,
        0,
    )?;
    ogg.write_packet(opus_tags(), serial, ogg::PacketWriteEndInfo::EndPage, 0)?;

    let mut frame = vec![0i16; frame_len];
    let mut packet = vec![0u8; OPUS_MAX_PACKET];
    for index in 0..packets {
        // The last frame can hold only the delay's silence and start past the
        // end of the audio.
        let start = (index * frame_len).min(samples.len());
        let available = (samples.len() - start).min(frame_len);
        frame[..available].copy_from_slice(&samples[start..start + available]);
        frame[available..].fill(0);
        let len = encoder
            .encode(&frame, &mut packet)
            .map_err(|err| anyhow!("Failed to encode Opus audio: {err}"))?;
        let last = index + 1 == packets;
        // The last page's granule marks where the real audio ends, so
        // players drop the padding.
        let granule = if last {
            end_granule
        } else {
            to_granule(((index + 1) * frame_len) as u64)
        };
        let end = if last {
            ogg::PacketWriteEndInfo::EndStream
        } else {
            ogg::PacketWriteEndInfo::NormalPacket
        };
        ogg.write_packet(packet[..len].to_vec(), serial, end, granule)?;
    }
    Ok(())
}

/// The identification header (RFC 7845 section 5.1).
fn opus_head(pre_skip: u16, input_sample_rate: u32) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(1); // channels
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_sample_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(0); // channel mapping family: mono/stereo
    head
}

/// The comment header (RFC 7845 section 5.2), with no comments.
fn opus_tags() -> Vec<u8> {
    let vendor = concat!("ostt ", env!("CARGO_PKG_VERSION"));
    let mut tags = Vec::with_capacity(16 + vendor.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor.as_bytes());
    tags.extend_from_slice(&0u32.to_le_bytes());
    tags
}

/// An Ogg stream serial number; it only has to differ between streams
/// chained in one file, so the clock is enough.
fn stream_serial() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x6f73_7474, |elapsed| {
            elapsed.subsec_nanos() ^ elapsed.as_secs() as u32
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::decode::decode_file_to_mono;

    fn speechlike(rate: u32, seconds: f32) -> Vec<i16> {
        let frames = (rate as f32 * seconds) as usize;
        (0..frames)
            .map(|i| {
                let t = i as f32 / rate as f32;
                let tone = (2.0 * std::f32::consts::PI * 220.0 * t).sin() * 0.4
                    + (2.0 * std::f32::consts::PI * 660.0 * t).sin() * 0.2;
                (tone * 32_767.0) as i16
            })
            .collect()
    }

    /// Correlation of two clips: 1.0 for identical waveforms.
    fn correlation(a: &[i16], b: &[i16]) -> f64 {
        let n = a.len().min(b.len());
        let (mut ab, mut aa, mut bb) = (0f64, 0f64, 0f64);
        for i in 0..n {
            let (x, y) = (f64::from(a[i]), f64::from(b[i]));
            ab += x * y;
            aa += x * x;
            bb += y * y;
        }
        ab / (aa.sqrt() * bb.sqrt())
    }

    #[test]
    fn wav_and_flac_round_trip_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let audio = speechlike(16_000, 1.3);
        for (name, write) in [
            (
                "a.wav",
                write_wav as fn(&Path, &[i16], u32) -> anyhow::Result<()>,
            ),
            ("a.flac", write_flac),
        ] {
            let path = dir.path().join(name);
            write(&path, &audio, 16_000).unwrap();
            assert_eq!(decode_file_to_mono(&path, 16_000).unwrap(), audio, "{name}");
        }
    }

    #[test]
    fn ogg_opus_round_trips_with_the_same_length_and_waveform() {
        let dir = tempfile::tempdir().unwrap();
        for rate in OPUS_RATES {
            for seconds in [0.013, 1.0, 2.71] {
                let audio = speechlike(rate, seconds);
                let path = dir.path().join(format!("{rate}-{seconds}.ogg"));
                write_ogg_opus(&path, &audio, rate, 24_000).unwrap();
                let decoded = decode_file_to_mono(&path, rate).unwrap();
                assert_eq!(decoded.len(), audio.len(), "{rate} Hz, {seconds} s");
                if seconds > 0.5 {
                    // Opus is lossy, but the waveform stays in step: audio
                    // shifted by the 6.5 ms encoder delay scores below 0.
                    let score = correlation(&audio, &decoded);
                    assert!(score > 0.8, "{rate} Hz, {seconds} s: correlation {score}");
                }
            }
        }
    }

    /// A recording that fails to encode is lost. The encoder's delay can need
    /// a last frame with no recorded audio in it, so every length within a
    /// frame must encode, whatever the microphone's buffers add up to.
    #[test]
    fn ogg_opus_encodes_every_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        let frame = 16_000 * OPUS_FRAME_MS as usize / 1_000;
        let audio = speechlike(16_000, 0.1);
        for len in frame..=2 * frame {
            write_ogg_opus(&path, &audio[..len], 16_000, 24_000).unwrap();
            let decoded = decode_file_to_mono(&path, 16_000).unwrap();
            assert_eq!(decoded.len(), len);
        }
    }

    #[test]
    fn ogg_opus_bitrate_sets_the_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let audio = speechlike(16_000, 10.0);
        let path = dir.path().join("a.ogg");
        write_ogg_opus(&path, &audio, 16_000, 24_000).unwrap();
        let bytes = std::fs::metadata(&path).unwrap().len();
        // 24 kbit/s for 10 s is 30 kB, plus Ogg framing.
        assert!((20_000..40_000).contains(&bytes), "{bytes} bytes");
    }

    #[test]
    fn ogg_opus_rejects_a_rate_opus_cannot_encode() {
        let dir = tempfile::tempdir().unwrap();
        let error = write_ogg_opus(&dir.path().join("a.ogg"), &[0; 100], 44_100, 24_000)
            .unwrap_err()
            .to_string();
        assert!(error.contains("44100 Hz"), "{error}");
    }

    #[test]
    fn empty_audio_still_makes_valid_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["e.wav", "e.ogg"] {
            let path = dir.path().join(name);
            match name {
                "e.wav" => write_wav(&path, &[], 16_000).unwrap(),
                _ => write_ogg_opus(&path, &[], 16_000, 24_000).unwrap(),
            }
            assert!(
                decode_file_to_mono(&path, 16_000).unwrap().is_empty(),
                "{name}"
            );
        }
    }

    #[test]
    fn flac_streaminfo_counts_only_full_blocks_as_the_minimum() {
        let dir = tempfile::tempdir().unwrap();
        // 4096-sample blocks plus a short last one.
        let audio = speechlike(16_000, 1.3);
        let path = dir.path().join("a.flac");
        write_flac(&path, &audio, 16_000).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes[8..10], bytes[10..12]);
        assert_eq!(u16::from_be_bytes([bytes[10], bytes[11]]), 4096);
    }
}
