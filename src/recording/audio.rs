//! Audio recording and saving.
//!
//! This module handles audio input device management, PCM sample capture, and
//! saving the recording. Audio is captured from the system's default input
//! device, converted to mono, and saved in the requested format: by OSTT's own
//! encoders, or by ffmpeg for formats only ffmpeg makes.

use crate::audio::output_format::{EncodePlan, NativeCodec, NativeFormat};
use crate::config::OsttConfig;

use super::ffmpeg::find_ffmpeg;
use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat};
use hound::WavWriter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;

/// Records audio from a specified or default input device.
///
/// Features:
/// - Captures from a specified input device or system default at its native sample rate
/// - Converts multi-channel audio to mono by averaging channels
/// - Saves WAV, FLAC or Ogg Opus itself, and other formats via ffmpeg
/// - Automatic cleanup of temporary files
/// - Pause and resume support
pub struct AudioRecorder {
    /// Actual recording sample rate from device, set after recording starts.
    sample_rate: u32,
    /// Recorded audio samples (i16 PCM mono)
    samples: Arc<Mutex<Vec<i16>>>,
    /// Highest absolute raw sample seen across all channels since the last read.
    /// Used for clipping detection on the un-downmixed signal, so a mono mic on
    /// a single channel of a multi-channel device is still detected as clipping.
    true_peak: Arc<AtomicU16>,
    /// Active audio input stream (kept alive during recording)
    stream: Option<cpal::Stream>,
    /// Number of channels in device's native format
    device_channels: usize,
    /// Whether recording is currently paused
    is_paused: Arc<AtomicBool>,
    /// Device name or "default" to use the system default device
    device: String,
    /// Frame count of the first buffer the device delivered, 0 until one arrives.
    /// A device can open successfully and still never deliver anything, which is
    /// otherwise indistinguishable from a silent room.
    first_buffer_frames: Arc<AtomicUsize>,
    /// First error the audio backend reported on the capture stream, if any.
    stream_error: Arc<Mutex<Option<String>>>,
}

impl AudioRecorder {
    /// Creates a new audio recorder for the configured input device.
    /// Call `sample_rate()` after `start_recording()` to get the device rate.
    pub fn new(config: &OsttConfig) -> Self {
        Self {
            sample_rate: 0,
            samples: Arc::new(Mutex::new(Vec::new())),
            true_peak: Arc::new(AtomicU16::new(0)),
            stream: None,
            device_channels: 1,
            is_paused: Arc::new(AtomicBool::new(false)),
            device: config.audio.device.clone(),
            first_buffer_frames: Arc::new(AtomicUsize::new(0)),
            stream_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Starts recording from the configured input device.
    ///
    /// # Errors
    /// - If the specified device is not available
    /// - If device configuration fails
    /// - If audio stream creation fails
    pub fn start_recording(&mut self) -> Result<()> {
        // Get device while suppressing ALSA library warnings
        let device = suppress_alsa_warnings(|| {
            let host = cpal::default_host();

            if self.device == "default" {
                host.default_input_device().ok_or_else(|| {
                    crate::error::AudioDeviceError::new("No audio input device available").into()
                })
            } else {
                // Try to find device by name or index
                find_device_by_name(&host, &self.device)
            }
        })?;

        let device_name = device
            .name()
            .unwrap_or_else(|_| "Unknown device".to_string());
        tracing::info!("Recording device: {}", device_name);

        let device_config = device.default_input_config().map_err(|e| {
            crate::error::AudioDeviceError::with_source(
                "Failed to read input device configuration",
                e.into(),
            )
        })?;
        let device_sample_rate = device_config.sample_rate().0;
        let num_channels = device_config.channels() as usize;
        let sample_format = device_config.sample_format();

        if device_sample_rate == 0 || num_channels == 0 {
            return Err(crate::error::AudioDeviceError::new(format!(
                "Invalid audio device configuration: {device_sample_rate}Hz, {num_channels} channels"
            ))
            .into());
        }

        tracing::debug!(
            "Device configuration: {}Hz, {} channels, {:?}",
            device_sample_rate,
            num_channels,
            sample_format
        );

        // Update to actual device parameters
        self.sample_rate = device_sample_rate;
        self.device_channels = num_channels;

        let stream_config: cpal::StreamConfig = device_config.into();
        let stream = match sample_format {
            SampleFormat::I16 => self.build_typed_stream::<i16>(&device, &stream_config),
            SampleFormat::F32 => self.build_typed_stream::<f32>(&device, &stream_config),
            SampleFormat::I32 => self.build_typed_stream::<i32>(&device, &stream_config),
            SampleFormat::U16 => self.build_typed_stream::<u16>(&device, &stream_config),
            other => Err(anyhow!("Unsupported input sample format: {other:?}")),
        }
        .map_err(|e| {
            crate::error::AudioDeviceError::with_source("Failed to create audio input stream", e)
        })?;

        // Start playback and store stream
        stream.play().map_err(|e| {
            crate::error::AudioDeviceError::with_source(
                "Failed to start audio input stream",
                e.into(),
            )
        })?;
        self.stream = Some(stream);

        tracing::debug!("Audio stream started");
        Ok(())
    }

    fn build_typed_stream<T>(
        &self,
        device: &cpal::Device,
        stream_config: &cpal::StreamConfig,
    ) -> Result<cpal::Stream>
    where
        T: cpal::SizedSample + Sample,
        i16: FromSample<T>,
    {
        let samples_arc = Arc::clone(&self.samples);
        let pause_arc = Arc::clone(&self.is_paused);
        let true_peak_arc = Arc::clone(&self.true_peak);
        let first_buffer_arc = Arc::clone(&self.first_buffer_frames);
        let stream_error_arc = Arc::clone(&self.stream_error);
        let callback_channels = self.device_channels;

        let stream = device.build_input_stream(
            stream_config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                // Before the pause check: a recording paused before the
                // first buffer arrives must not look like a dead device.
                note_device_delivery(&first_buffer_arc, data.len(), callback_channels);

                if !pause_arc.load(Ordering::Relaxed) {
                    // Track the peak of the raw, un-downmixed samples so a
                    // hot single channel still registers as clipping.
                    let peak = data
                        .iter()
                        .map(|&s| i16::from_sample(s).unsigned_abs())
                        .max()
                        .unwrap_or(0);
                    true_peak_arc.fetch_max(peak, Ordering::Relaxed);
                    Self::handle_audio_callback(data, &samples_arc, callback_channels);
                }
            },
            move |err| {
                tracing::error!("Audio stream error: {}", err);
                // Keep the first error so the recording loop can surface it;
                // the log alone left the user staring at a dead waveform.
                let mut slot = stream_error_arc
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if slot.is_none() {
                    *slot = Some(err.to_string());
                }
            },
            None,
        )?;
        Ok(stream)
    }

    /// Stops recording and saves audio to the specified output file.
    ///
    /// A native format is encoded directly. For an ffmpeg format the audio is
    /// first saved as a temporary WAV file, then converted with ffmpeg. Either
    /// way the recording appears only once encoding succeeds. If it fails, the
    /// recording is kept as a WAV file instead.
    ///
    /// Returns the path of the saved file, or `None` if nothing was recorded.
    ///
    /// # Arguments
    /// * `output_path` - Path where the final encoded audio will be saved
    /// * `plan` - How to encode it, from [`EncodePlan::resolve`]
    ///
    /// # Errors
    /// - If a temporary file cannot be created
    /// - If encoding fails
    pub(crate) fn stop_recording(
        &mut self,
        output_path: Option<PathBuf>,
        plan: &EncodePlan,
    ) -> Result<Option<PathBuf>> {
        // Stop the audio stream
        self.stream = None;

        let samples = std::mem::take(
            &mut *self
                .samples
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let sample_count = samples.len();

        if sample_count == 0 {
            tracing::warn!("Recording stopped with no samples captured");
            return Ok(None);
        }

        // Calculate and log recording duration
        let duration_secs = sample_count as f32 / self.sample_rate as f32;
        tracing::debug!(
            "Recording stopped: {:.2}s ({} samples at {}Hz)",
            duration_secs,
            sample_count,
            self.sample_rate
        );

        // Save in the requested format
        let Some(mut output_file) = output_path else {
            return Ok(None);
        };
        if let Err(err) = self.encode(&samples, &output_file, plan) {
            tracing::warn!("{err:#}. Keeping the recording as WAV instead.");
            output_file.set_extension("wav");
            let wav = |sample_rate| {
                EncodePlan::Native(NativeFormat {
                    codec: NativeCodec::Wav,
                    sample_rate,
                    bitrate: 0,
                })
            };
            // At the rate local models need, which also keeps uploads small;
            // as recorded if that fails too.
            self.encode(&samples, &output_file, &wav(Some(16_000)))
                .or_else(|_| self.encode(&samples, &output_file, &wav(None)))
                .map_err(|wav_err| {
                    err.context(format!("could not keep a WAV file either: {wav_err:#}"))
                })?;
        }

        // Log final file info
        let file_size = std::fs::metadata(&output_file)?.len();
        tracing::debug!(
            "Audio saved: {} ({} bytes, format: {:?})",
            output_file.display(),
            file_size,
            plan
        );
        Ok(Some(output_file))
    }

    /// Encodes `samples` to `output_file`, which appears only on success.
    fn encode(&self, samples: &[i16], output_file: &Path, plan: &EncodePlan) -> Result<()> {
        match plan {
            EncodePlan::Native(format) => {
                let temp_output = encoding_temp_file(output_file)?;
                let rate = self.sample_rate;
                // A bug in an encoder must not cost the recording either.
                std::panic::catch_unwind(|| {
                    crate::audio::encode_native(&temp_output, samples, rate, format)
                })
                .unwrap_or_else(|_| Err(anyhow!("the encoder crashed")))
                .context("audio encoding failed")?;
                temp_output
                    .persist(output_file)
                    .map_err(|err| anyhow!("Failed to persist encoded audio: {}", err.error))
            }
            EncodePlan::Ffmpeg(format) => {
                // Next to the recording, in the private recordings directory, as
                // a new file only this user can read; removed when dropped.
                let temp_wav = tempfile::Builder::new()
                    .prefix(".ostt-")
                    .suffix(".wav")
                    .tempfile_in(output_file.parent().unwrap_or(Path::new(".")))
                    .context("failed to create the temporary recording")?
                    .into_temp_path();

                self.save_wav(samples, &temp_wav)?;
                self.convert_with_ffmpeg(&temp_wav, output_file, format)
            }
        }
    }

    /// Handles incoming audio data from the audio callback.
    ///
    /// Converts multi-channel audio to mono by averaging all channels.
    fn handle_audio_callback<T>(data: &[T], samples_arc: &Arc<Mutex<Vec<i16>>>, num_channels: usize)
    where
        T: Sample,
        i16: FromSample<T>,
    {
        let mut samples = samples_arc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match num_channels {
            1 => {
                samples.extend(data.iter().map(|&s| i16::from_sample(s)));
            }
            2 => {
                // Stereo: average pairs of samples
                for chunk in data.as_chunks::<2>().0 {
                    let left = i16::from_sample(chunk[0]) as i32;
                    let right = i16::from_sample(chunk[1]) as i32;
                    let mono = ((left + right) / 2) as i16;
                    samples.push(mono);
                }
            }
            _ => {
                // Multi-channel: average all channels per sample
                for chunk in data.chunks_exact(num_channels) {
                    let sum: i32 = chunk.iter().map(|&s| i16::from_sample(s) as i32).sum();
                    let mono = (sum / num_channels as i32) as i16;
                    samples.push(mono);
                }
            }
        }
    }

    /// Saves audio samples as a temporary WAV file.
    ///
    /// This creates an uncompressed PCM WAV intermediate file that will be
    /// converted to the desired format by ffmpeg.
    fn save_wav(&self, samples: &[i16], path: &Path) -> Result<()> {
        let wav_spec = hound::WavSpec {
            channels: 1,
            sample_rate: self.sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };

        let mut writer = WavWriter::create(path, wav_spec)?;

        for &sample in samples {
            writer.write_sample(sample)?;
        }

        writer.finalize()?;
        tracing::debug!("Temporary WAV created: {}", path.display());
        Ok(())
    }

    /// Converts audio using ffmpeg based on format string.
    ///
    /// # Arguments
    /// * `input_wav` - Path to temporary WAV file
    /// * `output_path` - Final output file path
    /// * `format` - Format string: "codec [options]", e.g., "mp3 -ab 16k -ar 12000"
    ///
    /// The format string is parsed to extract the codec and any additional ffmpeg
    /// arguments. Mono conversion is always enforced.
    fn convert_with_ffmpeg(
        &self,
        input_wav: &Path,
        output_path: &Path,
        format: &str,
    ) -> Result<()> {
        // Parse codec and additional options from format string
        let format_parts: Vec<&str> = format.split_whitespace().collect();

        if format_parts.is_empty() {
            return Err(anyhow!("Invalid format string: empty"));
        }

        let codec = format_parts[0];

        // Find ffmpeg binary before building the conversion command.
        let ffmpeg_path = find_ffmpeg()?;

        let temp_output = encoding_temp_file(output_path)?;

        // Build ffmpeg command; pass -nostdin and null stdin so raw-mode TUI
        // keypresses cannot abort or hang encoding.
        let mut cmd = Command::new(&ffmpeg_path);
        cmd.stdin(Stdio::null())
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(input_wav)
            .arg("-acodec")
            .arg(codec)
            .arg("-ac")
            .arg("1") // Force mono
            .arg("-y"); // Overwrite temp output

        // Add any additional ffmpeg options from format string
        for option in &format_parts[1..] {
            cmd.arg(option);
        }

        cmd.arg(&temp_output);

        // Execute ffmpeg
        let output = cmd.output()?;

        if output.status.success() {
            let encoded_len = std::fs::metadata(&temp_output)
                .map(|m| m.len())
                .unwrap_or(0);
            if encoded_len == 0 {
                return Err(anyhow!("Audio encoding produced an empty file"));
            }
            temp_output
                .persist(output_path)
                .map_err(|err| anyhow!("Failed to persist encoded audio: {}", err.error))?;
            tracing::debug!("Audio converted to {} format", codec);
            Ok(())
        } else {
            let error_msg = String::from_utf8_lossy(&output.stderr);
            tracing::error!("ffmpeg conversion failed: {}", error_msg);
            Err(anyhow!("Audio encoding failed: {error_msg}"))
        }
    }

    // Getters for recorded data

    /// Returns a clone of all recorded samples.
    pub fn samples(&self) -> Vec<i16> {
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns up to `max_len` of the most recent recorded samples without
    /// cloning the entire recording buffer.
    pub fn recent_samples(&self, max_len: usize) -> Vec<i16> {
        let guard = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = guard.len().saturating_sub(max_len);
        guard[start..].to_vec()
    }

    /// Returns the number of recorded samples.
    pub fn sample_count(&self) -> usize {
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Returns the highest absolute raw sample seen across all channels since
    /// the last call, resetting the running peak to zero. Drives the clipping
    /// indicator from the un-downmixed signal.
    pub fn take_true_peak(&self) -> u16 {
        self.true_peak.swap(0, Ordering::Relaxed)
    }

    /// Returns the actual sample rate of the recording.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the frame count of the first buffer the device delivered, or
    /// `None` if it has not delivered anything yet. Silence still delivers
    /// buffers, so `None` means the capture stream itself is dead.
    pub fn first_buffer_frames(&self) -> Option<usize> {
        match self.first_buffer_frames.load(Ordering::Relaxed) {
            0 => None,
            frames => Some(frames),
        }
    }

    /// Takes the first error the audio backend reported on the capture stream.
    pub fn take_stream_error(&self) -> Option<String> {
        self.stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Returns the configured device name ("default" or a name/index).
    pub fn device(&self) -> &str {
        &self.device
    }

    /// Pauses recording without stopping the audio stream or losing samples.
    pub fn pause(&self) {
        self.is_paused.store(true, Ordering::Relaxed);
        tracing::debug!("Recording paused");
    }

    /// Resumes recording from a paused state.
    pub fn resume(&self) {
        self.is_paused.store(false, Ordering::Relaxed);
        tracing::debug!("Recording resumed");
    }

    /// Returns whether recording is currently paused.
    pub fn is_paused(&self) -> bool {
        self.is_paused.load(Ordering::Relaxed)
    }

    /// Toggles between paused and recording states.
    pub fn toggle_pause(&self) {
        let was_paused = self.is_paused.fetch_xor(true, Ordering::Relaxed);
        if !was_paused {
            tracing::debug!("Recording paused");
        } else {
            tracing::debug!("Recording resumed");
        }
    }
}

/// Records that the capture device delivered a buffer, keeping the frame count
/// of the first one.
///
/// Called for every buffer, silent ones included: a silent room still delivers
/// full buffers of zeros, so only the complete absence of buffers means the
/// capture stream is dead.
fn note_device_delivery(first_buffer_frames: &AtomicUsize, sample_len: usize, channels: usize) {
    let frames = sample_len.checked_div(channels).unwrap_or(0);
    if frames > 0 {
        let _ =
            first_buffer_frames.compare_exchange(0, frames, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// Finds an audio input device by name or numeric index.
///
/// # Arguments
/// * `host` - The cpal audio host
/// * `device_spec` - Either "default" for system default, a device name, or a numeric index (0, 1, 2, etc.)
///
/// # Errors
/// - If no device with the specified name/index is found
fn find_device_by_name(host: &cpal::Host, device_spec: &str) -> Result<cpal::Device> {
    // Try to parse as a numeric index first
    if let Ok(index) = device_spec.parse::<usize>() {
        let devices: Vec<_> = host
            .input_devices()
            .map_err(|e| {
                crate::error::AudioDeviceError::new(format!("Failed to enumerate devices: {e}"))
            })?
            .collect();
        let len = devices.len();
        if let Some(device) = devices.into_iter().nth(index) {
            return Ok(device);
        }
        return Err(crate::error::AudioDeviceError::new(format!(
            "Device index {index} is out of range (0-{})",
            len.saturating_sub(1)
        ))
        .into());
    }

    // Try to find by name
    let devices = host.input_devices().map_err(|e| {
        crate::error::AudioDeviceError::new(format!("Failed to enumerate devices: {e}"))
    })?;

    for device in devices {
        if let Ok(name) = device.name() {
            if name == device_spec {
                return Ok(device);
            }
        }
    }

    Err(crate::error::AudioDeviceError::new(format!(
        "Audio input device '{device_spec}' not found. Use 'ostt config list-devices' to see available devices."
    ))
    .into())
}

#[cfg(target_os = "linux")]
struct StderrRestoreGuard(libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for StderrRestoreGuard {
    fn drop(&mut self) {
        unsafe {
            libc::dup2(self.0, libc::STDERR_FILENO);
            libc::close(self.0);
        }
    }
}

/// Temporarily redirects stderr to /dev/null to suppress ALSA library warnings on Linux.
/// On non-Linux platforms, this is a no-op since ALSA doesn't exist.
#[cfg(target_os = "linux")]
fn suppress_alsa_warnings<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    static STDERR_LOCK: Mutex<()> = Mutex::new(());
    let _lock = STDERR_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // Open /dev/null for writing
    let dev_null = OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .map_err(|e| anyhow!("Failed to open /dev/null: {e}"))?;

    let dev_null_fd = dev_null.as_raw_fd();

    // Save the current stderr file descriptor
    let old_stderr = unsafe { libc::dup(libc::STDERR_FILENO) };
    if old_stderr == -1 {
        return Err(anyhow!("Failed to duplicate stderr"));
    }
    let _restore = StderrRestoreGuard(old_stderr);

    // Redirect stderr to /dev/null
    let redirect_result = unsafe { libc::dup2(dev_null_fd, libc::STDERR_FILENO) };
    if redirect_result == -1 {
        return Err(anyhow!("Failed to redirect stderr"));
    }

    // Execute the closure; `_restore` restores stderr even on panic.
    f()
}

/// On non-Linux platforms, no stderr suppression is needed since ALSA doesn't exist.
#[cfg(not(target_os = "linux"))]
fn suppress_alsa_warnings<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    f()
}

/// A temporary file next to `output_path`, with the same extension so
/// ffmpeg picks the right muxer. The recording is moved into place only once
/// encoding succeeds, so a failed run never leaves a corrupt recording in
/// history.
fn encoding_temp_file(output_path: &Path) -> Result<tempfile::TempPath> {
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("tmp");
    Ok(tempfile::Builder::new()
        .prefix(".ostt-enc-")
        .suffix(&format!(".{ext}"))
        .tempfile_in(output_path.parent().unwrap_or(Path::new(".")))
        .context("failed to create temporary encoded output file")?
        .into_temp_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_still_counts_as_a_delivering_device() {
        // A silent room delivers full buffers of zeros; only a dead capture
        // stream delivers nothing at all. Treating the two alike is what left
        // a broken audio stack looking like an ostt hang.
        let first_buffer_frames = AtomicUsize::new(0);

        note_device_delivery(&first_buffer_frames, 960, 2);

        assert_eq!(first_buffer_frames.load(Ordering::Relaxed), 480);
    }

    #[test]
    fn a_device_that_delivers_nothing_is_never_marked() {
        let first_buffer_frames = AtomicUsize::new(0);

        note_device_delivery(&first_buffer_frames, 0, 1);

        assert_eq!(first_buffer_frames.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn later_buffers_do_not_overwrite_the_first_frame_count() {
        // The logged count must describe the device's first read, so its
        // absence from the log localises the fault to audio startup.
        let first_buffer_frames = AtomicUsize::new(0);

        note_device_delivery(&first_buffer_frames, 480, 1);
        note_device_delivery(&first_buffer_frames, 960, 1);

        assert_eq!(first_buffer_frames.load(Ordering::Relaxed), 480);
    }

    #[test]
    fn recent_samples_returns_only_trailing_window() {
        let recorder = AudioRecorder::new(&OsttConfig::default());
        {
            let mut buf = recorder.samples.lock().unwrap();
            buf.extend(0_i16..10_000_i16);
        }
        assert_eq!(recorder.recent_samples(4), vec![9996, 9997, 9998, 9999]);
        assert_eq!(recorder.recent_samples(20_000).len(), 10_000);
    }

    /// The audio exists only in memory until it is saved, so a format that
    /// cannot be encoded must not cost the user the recording.
    #[test]
    fn a_recording_that_cannot_be_encoded_is_kept_as_wav() {
        let impossible = NativeFormat {
            codec: NativeCodec::OggOpus,
            sample_rate: None,
            // Below what libopus accepts.
            bitrate: 0,
        };
        for plan in [
            EncodePlan::Ffmpeg("no_such_codec -ar 48000".to_string()),
            EncodePlan::resolve("audio/mp3 -ab 16k", || true),
            EncodePlan::Native(impossible),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut recorder = AudioRecorder::new(&OsttConfig::default());
            recorder.sample_rate = 48_000;
            *recorder.samples.lock().unwrap() = vec![1_000; 4_800];

            let path = dir.path().join(format!("a.{}", plan.extension()));
            let saved = recorder.stop_recording(Some(path), &plan).unwrap();
            assert_eq!(saved, Some(dir.path().join("a.wav")));

            let files: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(files, ["a.wav"], "{plan:?}");
            let mut wav = hound::WavReader::open(dir.path().join("a.wav")).unwrap();
            // What local models need, and small enough to upload.
            assert_eq!(wav.spec().sample_rate, 16_000);
            assert_eq!(wav.samples::<i16>().count(), 1_600);
        }
    }

    #[test]
    fn handle_audio_callback_converts_f32_stereo_to_mono_i16() {
        let samples = Arc::new(Mutex::new(Vec::new()));
        AudioRecorder::handle_audio_callback(&[0.5_f32, 0.5_f32, -0.5_f32, -0.5_f32], &samples, 2);
        let out = samples.lock().unwrap();
        assert_eq!(out.len(), 2);
        assert!(out[0] > 16000 && out[0] < 17000);
        assert!(out[1] < -16000 && out[1] > -17000);
    }
}
