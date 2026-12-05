//! Audio longer than a model accepts in one decode.
//!
//! Some model families take a bounded amount of audio per decode: Moonshine
//! Streaming positions each 20 ms encoder frame in a 4096-entry table, so it
//! takes at most 81.92 s. Batch transcription splits longer audio into chunks
//! at quiet points, transcribes each one separately and joins the texts.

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
}
