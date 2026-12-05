//! Audio longer than a model accepts in one decode.
//!
//! Some model families take a bounded amount of audio per decode: Moonshine
//! Streaming positions each 20 ms encoder frame in a 4096-entry table, so it
//! takes at most 81.92 s. Batch transcription splits longer audio into chunks
//! at quiet points, and a stream rolls over to a new native stream at a pause
//! well before the limit. Each piece is transcribed separately and the texts
//! are joined.

use crate::transcription::engine::PartialTranscript;

const SAMPLES_PER_MS: usize = 16;

/// Architectures whose `max_audio_ms` is a hard input limit: transcribe.cpp
/// rejects longer audio with `InputTooLong`, or ends a stream there and drops
/// the rest. For moonshine, sensevoice and medasr the value is advisory (they
/// take any length), and whisper, parakeet and voxtral_realtime report 0.
const HARD_LIMIT_ARCHS: [&str; 2] = ["moonshine_streaming", "voxtral"];

/// The energy of 100 ms windows locates pauses.
const QUIET_WINDOW: usize = 100 * SAMPLES_PER_MS;

/// The shortest chunk limit, so that a chunk always has a window to cut in.
const MIN_CHUNK: usize = 2 * QUIET_WINDOW;

/// How far back from a chunk's longest length its batch cut may move to find a
/// pause.
const QUIET_SEARCH: usize = 20_000 * SAMPLES_PER_MS;

/// A stream segment rolls over at the first pause after this length. A
/// Moonshine Streaming partial re-decodes its whole segment, so shorter
/// segments keep a stream's partials fast.
const STREAM_SEGMENT: usize = 30_000 * SAMPLES_PER_MS;

/// The longest audio, in 16 kHz samples, to give one decode of a model that
/// reports `max_audio_ms`, or `None` when it reports no limit (or one too
/// short to split audio for). Keeps a 10% margin: voxtral's limit shifts with
/// the prompt.
pub(crate) fn chunk_limit(max_audio_ms: i64) -> Option<usize> {
    let max_audio_ms = usize::try_from(max_audio_ms).ok()?;
    Some(max_audio_ms * SAMPLES_PER_MS / 10 * 9).filter(|&limit| limit >= MIN_CHUNK)
}

/// [`chunk_limit`] for an architecture whose limit is a hard one, which ostt
/// splits audio for up front; `None` for every other architecture.
pub(crate) fn hard_chunk_limit(arch: &str, max_audio_ms: i64) -> Option<usize> {
    if HARD_LIMIT_ARCHS.contains(&arch) {
        chunk_limit(max_audio_ms)
    } else {
        None
    }
}

/// Splits `samples` into consecutive chunks of at most `limit` samples (a
/// [`chunk_limit`]), cutting each one in the quietest 100 ms window of its
/// last 20 seconds, so a cut rarely falls inside a word.
pub(crate) fn split_at_pauses(samples: &[f32], limit: usize) -> Vec<&[f32]> {
    debug_assert!(limit >= MIN_CHUNK, "chunk limit of {limit} samples");
    let search = QUIET_SEARCH.min(limit / 2);
    let mut chunks = Vec::new();
    let mut rest = samples;
    while rest.len() > limit {
        let start = limit - search;
        let quietest = rest[start..limit]
            .as_chunks::<QUIET_WINDOW>()
            .0
            .iter()
            .map(|window| energy(window))
            .enumerate()
            // The last of equally quiet windows, for fewer, longer chunks.
            .min_by(|(i, a), (j, b)| a.total_cmp(b).then(j.cmp(i)))
            .map_or(0, |(index, _)| index);
        // Cutting mid-window leaves some of the pause on each side.
        let cut = start + quietest * QUIET_WINDOW + QUIET_WINDOW / 2;
        let (chunk, tail) = rest.split_at(cut);
        chunks.push(chunk);
        rest = tail;
    }
    chunks.push(rest);
    chunks
}

/// Mean square of a window; for equal lengths it orders windows as RMS does.
fn energy(window: &[f32]) -> f32 {
    window.iter().map(|sample| sample * sample).sum::<f32>() / window.len() as f32
}

/// Joins the texts of consecutive pieces of audio with single spaces, leaving
/// out pieces without text, e.g. silence.
pub(crate) fn join_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    texts
        .into_iter()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Decides where a stream rolls over to a new segment: at the first quiet
/// 100 ms window once the segment is 30 seconds long, and at the chunk limit
/// at the latest. A window counts as quiet when it is no louder than the
/// quietest tenth of the segment's first 30 seconds, which adapts to the
/// microphone's noise floor; a 30-second segment of speech has more than that
/// in pauses.
#[derive(Debug)]
pub(crate) struct StreamSegmenter {
    limit: usize,
    soft_limit: usize,
    /// Samples in the current segment.
    len: usize,
    /// Sum of squares and length of the current, incomplete window.
    window_sum: f32,
    window_len: usize,
    /// Energies of the segment's windows up to `soft_limit`.
    energies: Vec<f32>,
    /// The quiet level, set once the segment passes `soft_limit`.
    quiet_level: Option<f32>,
}

impl StreamSegmenter {
    /// A segmenter for segments of at most `limit` samples (see
    /// [`hard_chunk_limit`]).
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            soft_limit: STREAM_SEGMENT.min(limit / 2),
            len: 0,
            window_sum: 0.0,
            window_len: 0,
            energies: Vec::new(),
            quiet_level: None,
        }
    }

    /// Takes the next `samples` of the stream. Returns how many of them end
    /// the current segment when it should roll over after them, or `None`
    /// when they all belong to it. The samples after a rollover start a new
    /// segment and must be passed in again.
    pub(crate) fn take(&mut self, samples: &[f32]) -> Option<usize> {
        for (index, sample) in samples.iter().enumerate() {
            self.len += 1;
            self.window_sum += sample * sample;
            self.window_len += 1;
            if self.len >= self.limit
                || (self.window_len == QUIET_WINDOW && self.window_ends_quiet())
            {
                *self = Self::new(self.limit);
                return Some(index + 1);
            }
        }
        None
    }

    /// Closes the complete current window; true when the segment should roll
    /// over after it.
    fn window_ends_quiet(&mut self) -> bool {
        let energy = self.window_sum / QUIET_WINDOW as f32;
        self.window_sum = 0.0;
        self.window_len = 0;
        if self.len <= self.soft_limit {
            self.energies.push(energy);
            return false;
        }
        let energies = &mut self.energies;
        let quiet_level = *self.quiet_level.get_or_insert_with(|| {
            if energies.is_empty() {
                return f32::INFINITY;
            }
            let tenth = energies.len() / 10;
            *energies.select_nth_unstable_by(tenth, f32::total_cmp).1
        });
        energy <= quiet_level
    }
}

/// The text of a stream made of consecutive native segments. Partials stay
/// cumulative across segments: the finished segments' text leads `committed`.
#[derive(Debug, Default)]
pub(crate) struct SegmentedText {
    finished: String,
}

impl SegmentedText {
    /// Adds the final text of a finished segment.
    pub(crate) fn finish_segment(&mut self, text: &str) {
        self.finished = join_texts([self.finished.as_str(), text]);
    }

    /// The whole stream's partial, given the current segment's.
    pub(crate) fn partial(&self, committed: String, tentative: String) -> PartialTranscript {
        let committed = if self.finished.is_empty() {
            committed
        } else if committed.trim().is_empty() {
            self.finished.clone()
        } else {
            format!("{} {}", self.finished, committed.trim_start())
        };
        PartialTranscript {
            committed,
            tentative,
        }
    }

    /// The final transcript of the stream.
    pub(crate) fn into_text(self) -> String {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: usize = 1000 * SAMPLES_PER_MS;

    /// `seconds` of a loud tone standing in for speech.
    fn speech(seconds: f32) -> Vec<f32> {
        (0..(seconds * SECOND as f32) as usize)
            .map(|i| 0.5 * (i as f32 * 0.07).sin())
            .collect()
    }

    /// `seconds` of faint noise standing in for a pause.
    fn pause(seconds: f32) -> Vec<f32> {
        (0..(seconds * SECOND as f32) as usize)
            .map(|i| if i % 2 == 0 { 0.001 } else { -0.001 })
            .collect()
    }

    fn concat(parts: &[Vec<f32>]) -> Vec<f32> {
        parts.concat()
    }

    #[test]
    fn moonshine_streaming_limit_is_hard_and_kept_with_a_margin() {
        // 81.92 s is where transcribe.cpp 0.4.0 aborted the process.
        let limit = hard_chunk_limit("moonshine_streaming", 81_920).unwrap();
        assert!(limit < 81_920 * SAMPLES_PER_MS);
        assert!(limit > 70 * SECOND, "chunks should stay long: {limit}");
    }

    #[test]
    fn advisory_and_absent_limits_do_not_split_audio_up_front() {
        // Moonshine's ~48 s is advisory: it takes longer audio.
        assert_eq!(hard_chunk_limit("moonshine", 48_500), None);
        // voxtral_realtime and parakeet report no limit.
        assert_eq!(hard_chunk_limit("voxtral_realtime", 0), None);
        assert_eq!(hard_chunk_limit("parakeet", 0), None);
        assert_eq!(chunk_limit(0), None);
        assert_eq!(chunk_limit(-1), None);
    }

    #[test]
    fn audio_within_the_limit_is_one_chunk() {
        let audio = speech(5.0);
        assert_eq!(split_at_pauses(&audio, 10 * SECOND), vec![&audio[..]]);
    }

    #[test]
    fn long_audio_is_cut_in_the_pause_before_the_limit() {
        // Speech with a pause at 50-51 s; the limit is 60 s.
        let audio = concat(&[speech(50.0), pause(1.0), speech(30.0)]);
        let chunks = split_at_pauses(&audio, 60 * SECOND);
        assert_eq!(chunks.len(), 2);
        let cut = chunks[0].len();
        assert!(
            (50 * SECOND..51 * SECOND).contains(&cut),
            "cut at {} s, outside the pause",
            cut as f32 / SECOND as f32
        );
        assert_eq!(chunks.concat(), audio, "no audio may be lost or repeated");
    }

    #[test]
    fn every_chunk_respects_the_limit_without_a_pause() {
        let audio = speech(200.0);
        let limit = 60 * SECOND;
        let chunks = split_at_pauses(&audio, limit);
        assert!(chunks.iter().all(|chunk| chunk.len() <= limit));
        assert_eq!(chunks.concat(), audio);
    }

    #[test]
    fn silence_is_split_into_as_few_chunks_as_the_limit_allows() {
        let audio = vec![0.0; 150 * SECOND];
        let chunks = split_at_pauses(&audio, 60 * SECOND);
        assert_eq!(chunks.len(), 3);
        assert!(chunks[0].len() > 59 * SECOND);
    }

    #[test]
    fn texts_are_joined_with_single_spaces_skipping_silent_pieces() {
        assert_eq!(
            join_texts([" And so, ", "", "my fellow Americans", "  "]),
            "And so, my fellow Americans"
        );
        assert_eq!(join_texts([""; 3]), "");
    }

    /// Feeds `audio` to `segmenter` in `chunk`-sample pieces and returns the
    /// segment lengths, the last one unfinished.
    fn segment_lengths(segmenter: &mut StreamSegmenter, audio: &[f32], chunk: usize) -> Vec<usize> {
        let mut lengths = vec![0];
        for mut piece in audio.chunks(chunk) {
            while let Some(taken) = segmenter.take(piece) {
                *lengths.last_mut().unwrap() += taken;
                lengths.push(0);
                piece = &piece[taken..];
            }
            *lengths.last_mut().unwrap() += piece.len();
        }
        lengths
    }

    #[test]
    fn a_stream_rolls_over_at_the_first_pause_after_thirty_seconds() {
        // Pauses before 30 s set the quiet level; the one at 40 s is the
        // first after it.
        let mut audio = Vec::new();
        for _ in 0..6 {
            audio.extend(speech(4.0));
            audio.extend(pause(1.0));
        }
        audio.extend(speech(10.0));
        audio.extend(pause(0.5));
        audio.extend(speech(5.0));
        let limit = hard_chunk_limit("moonshine_streaming", 81_920).unwrap();
        // Odd piece sizes, as audio arrives from a pipe.
        let lengths = segment_lengths(&mut StreamSegmenter::new(limit), &audio, 1234);
        assert_eq!(lengths.len(), 2, "{lengths:?}");
        assert!(
            (40 * SECOND..(40.5 * SECOND as f32) as usize).contains(&lengths[0]),
            "rolled over at {} s, outside the pause",
            lengths[0] as f32 / SECOND as f32
        );
        assert_eq!(lengths.iter().sum::<usize>(), audio.len());
    }

    #[test]
    fn a_stream_never_runs_past_the_limit() {
        let audio = speech(200.0);
        let limit = hard_chunk_limit("moonshine_streaming", 81_920).unwrap();
        let lengths = segment_lengths(&mut StreamSegmenter::new(limit), &audio, 3200);
        // Steady sound has no pause, so a segment ends at one of its quietest
        // windows after 30 s, and never past the limit.
        assert!(lengths.iter().all(|&len| len <= limit), "{lengths:?}");
        assert_eq!(lengths.iter().sum::<usize>(), audio.len());
    }

    #[test]
    fn a_stream_of_loud_speech_after_quiet_speech_is_cut_at_the_limit() {
        // Quiet speech sets a low quiet level that the loud speech never
        // reaches, so only the limit ends the segment.
        let quiet: Vec<f32> = speech(30.0).iter().map(|s| s * 0.01).collect();
        let audio = concat(&[quiet, speech(70.0)]);
        let limit = hard_chunk_limit("moonshine_streaming", 81_920).unwrap();
        let lengths = segment_lengths(&mut StreamSegmenter::new(limit), &audio, 4096);
        assert_eq!(lengths[0], limit, "{lengths:?}");
    }

    #[test]
    fn partials_stay_cumulative_across_segments() {
        let mut text = SegmentedText::default();
        // The first segment's partials are the native ones, unchanged.
        assert_eq!(
            text.partial("And so".into(), " my".into()),
            PartialTranscript {
                committed: "And so".into(),
                tentative: " my".into()
            }
        );
        text.finish_segment(" And so, my fellow Americans, ");
        // A new segment that has no text yet still shows the earlier text.
        assert_eq!(
            text.partial(String::new(), String::new()).committed,
            "And so, my fellow Americans,"
        );
        assert_eq!(
            text.partial(" ask not".into(), " what".into()),
            PartialTranscript {
                committed: "And so, my fellow Americans, ask not".into(),
                tentative: " what".into()
            }
        );
        // A silent segment adds nothing.
        text.finish_segment("");
        text.finish_segment("ask not what your country can do for you.");
        assert_eq!(
            text.into_text(),
            "And so, my fellow Americans, ask not what your country can do for you."
        );
    }
}
