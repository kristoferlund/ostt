//! Sample-rate conversion for mono audio, fed in pieces of any size.

use anyhow::{anyhow, Context};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

/// Input frames per resampler call.
const CHUNK_FRAMES: usize = 1024;

/// Converts mono audio from one sample rate to another.
///
/// Feed it with [`push`](Self::push) as audio arrives, then call
/// [`finish`](Self::finish). The output is exactly as long as the input
/// at the new rate, without the resampler's start-up delay.
pub(crate) struct MonoResampler {
    inner: Option<Fft<f32>>,
    pending: Vec<f32>,
    scratch: Vec<f32>,
    delay_left: usize,
    frames_in: u64,
    frames_out: u64,
    from_rate: u32,
    to_rate: u32,
}

impl MonoResampler {
    pub(crate) fn new(from_rate: u32, to_rate: u32) -> anyhow::Result<Self> {
        if from_rate == 0 || to_rate == 0 {
            return Err(anyhow!(
                "cannot resample from {from_rate} Hz to {to_rate} Hz"
            ));
        }
        let inner = if from_rate == to_rate {
            None
        } else {
            Some(
                Fft::<f32>::new(
                    from_rate as usize,
                    to_rate as usize,
                    CHUNK_FRAMES,
                    1,
                    FixedSync::Input,
                )
                .context("failed to set up the resampler")?,
            )
        };
        let delay_left = inner.as_ref().map_or(0, Resampler::output_delay);
        let scratch = vec![0.0; inner.as_ref().map_or(0, Resampler::output_frames_max)];
        Ok(Self {
            inner,
            pending: Vec::new(),
            scratch,
            delay_left,
            frames_in: 0,
            frames_out: 0,
            from_rate,
            to_rate,
        })
    }

    /// Resamples `input`, appending the audio ready so far to `out`.
    pub(crate) fn push(&mut self, input: &[f32], out: &mut Vec<f32>) -> anyhow::Result<()> {
        self.frames_in += input.len() as u64;
        if self.inner.is_none() {
            out.extend_from_slice(input);
            self.frames_out += input.len() as u64;
            return Ok(());
        }
        self.pending.extend_from_slice(input);
        let mut start = 0;
        while self.pending.len() - start >= CHUNK_FRAMES {
            self.process(start, None, out)?;
            start += CHUNK_FRAMES;
        }
        self.pending.drain(..start);
        Ok(())
    }

    /// Resamples what is left and appends it to `out`.
    pub(crate) fn finish(mut self, out: &mut Vec<f32>) -> anyhow::Result<()> {
        if self.inner.is_none() {
            return Ok(());
        }
        let expected =
            (self.frames_in * u64::from(self.to_rate)).div_ceil(u64::from(self.from_rate));
        let tail = self.pending.len();
        self.pending.resize(CHUNK_FRAMES, 0.0);
        self.process(0, Some(tail), out)?;
        // Flush the resampler's delay with silence until all input is out.
        self.pending.fill(0.0);
        while self.frames_out < expected {
            self.process(0, Some(0), out)?;
        }
        let surplus = (self.frames_out - expected) as usize;
        out.truncate(out.len() - surplus);
        Ok(())
    }

    fn process(
        &mut self,
        start: usize,
        partial_len: Option<usize>,
        out: &mut Vec<f32>,
    ) -> anyhow::Result<()> {
        let inner = self.inner.as_mut().expect("only called when resampling");
        let input =
            InterleavedSlice::new(&self.pending[start..start + CHUNK_FRAMES], 1, CHUNK_FRAMES)
                .map_err(|err| anyhow!("resampler input: {err}"))?;
        let frames = self.scratch.len();
        let mut output = InterleavedSlice::new_mut(&mut self.scratch, 1, frames)
            .map_err(|err| anyhow!("resampler output: {err}"))?;
        let mut indexing = Indexing::new();
        if let Some(len) = partial_len {
            indexing = indexing.partial_len(len);
        }
        let (_, produced) = inner
            .process_into_buffer(&input, &mut output, Some(&indexing))
            .context("failed to resample audio")?;
        let skip = self.delay_left.min(produced);
        self.delay_left -= skip;
        out.extend_from_slice(&self.scratch[skip..produced]);
        self.frames_out += (produced - skip) as u64;
        Ok(())
    }
}

/// Resamples a whole mono clip.
pub(crate) fn resample_mono(
    input: &[f32],
    from_rate: u32,
    to_rate: u32,
) -> anyhow::Result<Vec<f32>> {
    let mut resampler = MonoResampler::new(from_rate, to_rate)?;
    let mut out = Vec::with_capacity(
        (input.len() as u64 * u64::from(to_rate) / u64::from(from_rate.max(1))) as usize + 1,
    );
    resampler.push(input, &mut out)?;
    resampler.finish(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    /// Estimates the frequency of a clean sine from its zero crossings.
    fn frequency(samples: &[f32], rate: u32) -> f32 {
        let crossings = samples
            .windows(2)
            .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
            .count();
        crossings as f32 * rate as f32 / samples.len() as f32
    }

    #[test]
    fn output_length_matches_the_new_rate_exactly() {
        for (from, to, frames) in [
            (48_000, 16_000, 48_000),
            (44_100, 16_000, 44_100 * 3 + 17),
            (16_000, 24_000, 999),
            (8_000, 16_000, 1),
            (22_050, 16_000, 0),
        ] {
            let out = resample_mono(&sine(440.0, from, frames), from, to).unwrap();
            let expected = (frames as u64 * to as u64).div_ceil(from as u64) as usize;
            assert_eq!(out.len(), expected, "{from} -> {to}, {frames} frames");
        }
    }

    #[test]
    fn keeps_pitch_and_level_and_starts_without_delay() {
        let input = sine(440.0, 44_100, 44_100);
        let out = resample_mono(&input, 44_100, 16_000).unwrap();
        let body = &out[1_000..15_000];
        assert!((frequency(body, 16_000) - 440.0).abs() < 2.0);
        let peak = body.iter().fold(0f32, |max, s| max.max(s.abs()));
        assert!((peak - 0.5).abs() < 0.02, "peak {peak}");
        // A sine starting at 0 rises at once: the delay was trimmed.
        assert!(out[8] > 0.05, "{:?}", &out[..10]);
    }

    #[test]
    fn pieces_of_any_size_give_the_same_audio_as_one_call() {
        let input = sine(300.0, 48_000, 10_000);
        let whole = resample_mono(&input, 48_000, 16_000).unwrap();
        let mut resampler = MonoResampler::new(48_000, 16_000).unwrap();
        let mut pieces = Vec::new();
        for piece in input.chunks(333) {
            resampler.push(piece, &mut pieces).unwrap();
        }
        resampler.finish(&mut pieces).unwrap();
        assert_eq!(whole, pieces);
    }

    #[test]
    fn same_rate_passes_audio_through() {
        let input = sine(300.0, 16_000, 1_234);
        assert_eq!(resample_mono(&input, 16_000, 16_000).unwrap(), input);
    }
}
