//! Turns an `output_format` setting into a way to save a recording.
//!
//! The setting keeps ffmpeg's syntax, `"codec [options]"`, so configs written
//! for earlier versions keep working. OSTT encodes WAV (`pcm_s16le`), FLAC
//! (`flac`) and Ogg Opus (`libopus`, `opus`) itself and reads the options
//! `-ar`, `-b:a`/`-ab` and `-ac 1`. Other codecs, and options OSTT does not
//! know, go to ffmpeg when it is installed. Without ffmpeg, OSTT saves the
//! nearest format it can make itself and logs a warning.

use super::encode::OPUS_RATES;

/// Default for cloud models: Ogg Opus at 24 kbit/s, 16 kHz.
pub(crate) const DEFAULT_OUTPUT_FORMAT: &str = "libopus -b:a 24k -ar 16000";

const DEFAULT_OPUS_BITRATE: u32 = 24_000;
const DEFAULT_OPUS_RATE: u32 = 16_000;

/// The highest rate the FLAC encoder (flacenc) accepts.
const MAX_FLAC_RATE: u32 = 96_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeCodec {
    Wav,
    Flac,
    OggOpus,
}

/// A recording format OSTT writes itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NativeFormat {
    pub(crate) codec: NativeCodec,
    /// Output sample rate; `None` keeps the microphone's rate.
    pub(crate) sample_rate: Option<u32>,
    /// Bits per second, for Opus.
    pub(crate) bitrate: u32,
}

impl NativeFormat {
    /// The sample rate to encode at, given the microphone's rate.
    pub(crate) fn encode_rate(&self, input_rate: u32) -> u32 {
        let rate = self.sample_rate.unwrap_or(input_rate);
        match self.codec {
            // The lowest Opus rate at or above the request.
            NativeCodec::OggOpus => OPUS_RATES
                .into_iter()
                .find(|&opus_rate| opus_rate >= rate)
                .unwrap_or(48_000),
            NativeCodec::Flac => rate.min(MAX_FLAC_RATE),
            NativeCodec::Wav => rate,
        }
    }

    pub(crate) fn extension(&self) -> &'static str {
        match self.codec {
            NativeCodec::Wav => "wav",
            NativeCodec::Flac => "flac",
            NativeCodec::OggOpus => "ogg",
        }
    }
}

/// How a recording is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EncodePlan {
    Native(NativeFormat),
    /// Hand the setting to ffmpeg as before.
    Ffmpeg(String),
}

impl EncodePlan {
    /// Chooses how to save audio for `output_format`. `ffmpeg_installed` is
    /// only asked when the setting needs ffmpeg.
    pub(crate) fn resolve(output_format: &str, ffmpeg_installed: impl FnOnce() -> bool) -> Self {
        let parsed = parse(output_format);
        match parsed {
            Parsed::Native(format, unknown) if unknown.is_empty() => Self::Native(format),
            Parsed::Native(format, unknown) => {
                if ffmpeg_installed() {
                    Self::Ffmpeg(output_format.to_string())
                } else {
                    tracing::warn!(
                        "ffmpeg is not installed, so the output_format options {} in '{output_format}' are ignored",
                        unknown.join(" ")
                    );
                    Self::Native(format)
                }
            }
            Parsed::Other(codec) => {
                if ffmpeg_installed() {
                    return Self::Ffmpeg(output_format.to_string());
                }
                let fallback = fallback_for(codec);
                tracing::warn!(
                    "ffmpeg is not installed, so the output_format '{output_format}' cannot be encoded; saving {} instead",
                    describe(&fallback)
                );
                Self::Native(fallback)
            }
        }
    }

    /// The recording file's extension.
    pub(crate) fn extension(&self) -> &str {
        match self {
            Self::Native(format) => format.extension(),
            Self::Ffmpeg(output_format) => ffmpeg_extension(output_format),
        }
    }
}

enum Parsed<'a> {
    /// A native codec, with any options OSTT does not know.
    Native(NativeFormat, Vec<&'a str>),
    /// Another codec, by name.
    Other(&'a str),
}

fn parse(output_format: &str) -> Parsed<'_> {
    let mut parts = output_format.split_whitespace();
    let codec = match parts.next() {
        Some("pcm_s16le") => NativeCodec::Wav,
        Some("flac") => NativeCodec::Flac,
        Some("libopus" | "opus") => NativeCodec::OggOpus,
        Some(other) => return Parsed::Other(other),
        None => return Parsed::Other(""),
    };
    let mut format = NativeFormat {
        codec,
        sample_rate: None,
        bitrate: DEFAULT_OPUS_BITRATE,
    };
    let mut unknown = Vec::new();
    while let Some(option) = parts.next() {
        let value = match option {
            "-ar" | "-b:a" | "-ab" | "-ac" => parts.next(),
            _ => {
                unknown.push(option);
                continue;
            }
        };
        let understood = match (option, value) {
            ("-ar", Some(value)) => value
                .parse::<u32>()
                .ok()
                .filter(|&rate| rate > 0)
                .map(|rate| format.sample_rate = Some(rate))
                .is_some(),
            ("-b:a" | "-ab", Some(value)) => parse_bitrate(value)
                .map(|bitrate| format.bitrate = bitrate)
                .is_some(),
            // Recordings are always mono.
            ("-ac", Some("1")) => true,
            _ => false,
        };
        if !understood {
            unknown.push(option);
            if let Some(value) = value {
                unknown.push(value);
            }
        }
    }
    Parsed::Native(format, unknown)
}

/// Parses `24k`, `24K` or `24000` as bits per second.
fn parse_bitrate(value: &str) -> Option<u32> {
    let (digits, scale) = match value.strip_suffix(['k', 'K']) {
        Some(digits) => (digits, 1_000),
        None => (value, 1),
    };
    let bitrate = digits.parse::<u32>().ok()?.checked_mul(scale)?;
    // libopus accepts 500 bit/s to 512 kbit/s.
    (500..=512_000).contains(&bitrate).then_some(bitrate)
}

/// What to save instead of a format only ffmpeg makes.
fn fallback_for(codec: &str) -> NativeFormat {
    if codec.starts_with("pcm_") {
        NativeFormat {
            codec: NativeCodec::Wav,
            sample_rate: None,
            bitrate: DEFAULT_OPUS_BITRATE,
        }
    } else if codec == "alac" {
        // Lossless stays lossless.
        NativeFormat {
            codec: NativeCodec::Flac,
            sample_rate: None,
            bitrate: DEFAULT_OPUS_BITRATE,
        }
    } else {
        NativeFormat {
            codec: NativeCodec::OggOpus,
            sample_rate: Some(DEFAULT_OPUS_RATE),
            bitrate: DEFAULT_OPUS_BITRATE,
        }
    }
}

fn describe(format: &NativeFormat) -> String {
    match format.codec {
        NativeCodec::Wav => "16-bit WAV".to_string(),
        NativeCodec::Flac => "FLAC".to_string(),
        NativeCodec::OggOpus => format!("Ogg Opus at {} kbit/s", format.bitrate / 1_000),
    }
}

/// The file extension ffmpeg needs to pick its container for `output_format`.
fn ffmpeg_extension(output_format: &str) -> &str {
    match output_format.split_whitespace().next().unwrap_or("mp3") {
        "libmp3lame" => "mp3",
        "opus" | "libopus" | "libvorbis" | "vorbis" => "ogg",
        "flac" => "flac",
        "aac" | "libfdk_aac" | "alac" => "m4a",
        codec if codec.starts_with("pcm_") => "wav",
        // Not a codec; the slash would name a folder.
        codec if codec.contains('/') => "mp3",
        codec => codec,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native(codec: NativeCodec, sample_rate: Option<u32>, bitrate: u32) -> EncodePlan {
        EncodePlan::Native(NativeFormat {
            codec,
            sample_rate,
            bitrate,
        })
    }

    fn no_ffmpeg() -> bool {
        false
    }

    fn ffmpeg_must_not_be_asked() -> bool {
        panic!("a native format must not look for ffmpeg")
    }

    #[test]
    fn native_formats_never_look_for_ffmpeg() {
        let cases = [
            (
                DEFAULT_OUTPUT_FORMAT,
                native(NativeCodec::OggOpus, Some(16_000), 24_000),
            ),
            (
                "libopus -ab 32k -ar 16000 -ac 1",
                native(NativeCodec::OggOpus, Some(16_000), 32_000),
            ),
            ("opus", native(NativeCodec::OggOpus, None, 24_000)),
            (
                "pcm_s16le -ar 16000",
                native(NativeCodec::Wav, Some(16_000), 24_000),
            ),
            ("pcm_s16le", native(NativeCodec::Wav, None, 24_000)),
            (
                "flac -ar 16000",
                native(NativeCodec::Flac, Some(16_000), 24_000),
            ),
            (
                "libopus -b:a 24000",
                native(NativeCodec::OggOpus, None, 24_000),
            ),
        ];
        for (format, expected) in cases {
            assert_eq!(
                EncodePlan::resolve(format, ffmpeg_must_not_be_asked),
                expected,
                "{format}"
            );
        }
    }

    #[test]
    fn other_codecs_and_unknown_options_use_ffmpeg_when_installed() {
        for format in [
            "mp3 -ab 16k -ar 12000",
            "aac -ab 32k -ar 16000",
            "pcm_f32le",
            "flac -compression_level 12",
            "libopus -application voip",
            "libopus -ar 16000 -ac 2",
        ] {
            assert_eq!(
                EncodePlan::resolve(format, || true),
                EncodePlan::Ffmpeg(format.to_string()),
                "{format}"
            );
        }
    }

    #[test]
    fn without_ffmpeg_saves_the_nearest_native_format() {
        let opus = native(NativeCodec::OggOpus, Some(16_000), 24_000);
        assert_eq!(
            EncodePlan::resolve("mp3 -ab 16k -ar 12000", no_ffmpeg),
            opus
        );
        assert_eq!(EncodePlan::resolve("aac -ab 32k", no_ffmpeg), opus);
        assert_eq!(
            EncodePlan::resolve("pcm_f32le -ar 48000", no_ffmpeg),
            native(NativeCodec::Wav, None, 24_000)
        );
        assert_eq!(
            EncodePlan::resolve("alac", no_ffmpeg),
            native(NativeCodec::Flac, None, 24_000)
        );
        // Known options are kept, unknown ones dropped.
        assert_eq!(
            EncodePlan::resolve("flac -ar 16000 -compression_level 12", no_ffmpeg),
            native(NativeCodec::Flac, Some(16_000), 24_000)
        );
    }

    #[test]
    fn extensions_match_the_saved_format() {
        assert_eq!(
            EncodePlan::resolve(DEFAULT_OUTPUT_FORMAT, no_ffmpeg).extension(),
            "ogg"
        );
        assert_eq!(
            EncodePlan::resolve("pcm_s16le", no_ffmpeg).extension(),
            "wav"
        );
        assert_eq!(EncodePlan::resolve("flac", no_ffmpeg).extension(), "flac");
        assert_eq!(
            EncodePlan::resolve("mp3 -ab 16k", no_ffmpeg).extension(),
            "ogg"
        );
        for (format, extension) in [
            ("mp3 -ab 16k", "mp3"),
            ("libmp3lame -q:a 2", "mp3"),
            ("libvorbis", "ogg"),
            ("aac", "m4a"),
            ("alac", "m4a"),
            ("pcm_f32le", "wav"),
            ("flac -compression_level 5", "flac"),
        ] {
            assert_eq!(
                EncodePlan::resolve(format, || true).extension(),
                extension,
                "{format}"
            );
        }
    }

    #[test]
    fn opus_encodes_at_the_lowest_opus_rate_that_keeps_the_request() {
        let opus = |rate| NativeFormat {
            codec: NativeCodec::OggOpus,
            sample_rate: rate,
            bitrate: 24_000,
        };
        assert_eq!(opus(Some(16_000)).encode_rate(48_000), 16_000);
        assert_eq!(opus(Some(12_000)).encode_rate(48_000), 12_000);
        assert_eq!(opus(Some(22_050)).encode_rate(48_000), 24_000);
        assert_eq!(opus(Some(96_000)).encode_rate(48_000), 48_000);
        assert_eq!(opus(None).encode_rate(44_100), 48_000);
        let wav = NativeFormat {
            codec: NativeCodec::Wav,
            sample_rate: None,
            bitrate: 24_000,
        };
        assert_eq!(wav.encode_rate(44_100), 44_100);
    }

    /// Studio interfaces record at up to 192 kHz, and a recording that fails
    /// to encode is lost.
    #[test]
    fn flac_saves_recordings_above_its_highest_rate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.flac");
        for output_format in ["flac", "flac -ar 192000"] {
            let EncodePlan::Native(format) = EncodePlan::resolve(output_format, || true) else {
                panic!("{output_format} should not need ffmpeg");
            };
            crate::audio::encode_native(&path, &[0; 19_200], 192_000, &format).unwrap();
            let decoded = crate::audio::decode::decode_file_to_mono(&path, 96_000).unwrap();
            assert_eq!(decoded.len(), 9_600, "{output_format}");
        }
        let EncodePlan::Native(flac) = EncodePlan::resolve("flac", || true) else {
            unreachable!()
        };
        assert_eq!(flac.encode_rate(48_000), 48_000);
    }

    #[test]
    fn bitrates_parse_with_or_without_k() {
        assert_eq!(parse_bitrate("24k"), Some(24_000));
        assert_eq!(parse_bitrate("32K"), Some(32_000));
        assert_eq!(parse_bitrate("16000"), Some(16_000));
        assert_eq!(parse_bitrate("0"), None);
        assert_eq!(parse_bitrate("lots"), None);
        assert_eq!(parse_bitrate("9999999k"), None);
    }
}
