use std::io;

use base64::{Engine as _, engine::general_purpose::STANDARD};

use crate::application_wire::invalid;

const MAX_PCM_BYTES: usize = 120 * 16_000 * 2;
pub(super) const MAX_ENCODED_BYTES: usize = MAX_PCM_BYTES.div_ceil(3) * 4;
pub(super) const SAMPLE_RATE: usize = 24_000;
pub(super) const CHUNK_BYTES: usize = 24_000;

/// Validates the actual decoded size and alignment of a mono PCM16 recording.
pub(crate) fn decode(encoded: &str) -> io::Result<Vec<u8>> {
    let pcm = STANDARD
        .decode(encoded)
        .map_err(|_| invalid("Invalid dictation recording."))?;
    if !(2..=MAX_PCM_BYTES).contains(&pcm.len()) || !pcm.len().is_multiple_of(2) {
        return Err(invalid("Invalid PCM audio."));
    }
    Ok(pcm)
}

/// Resamples PCM16 from 16 to 24 kHz and appends a second of silence for the server VAD.
pub(super) fn prepare(pcm: &[u8]) -> Vec<u8> {
    let samples = pcm.len() / 2;
    let output_samples = samples * 3 / 2;
    let mut output = Vec::with_capacity((output_samples + SAMPLE_RATE) * 2);
    let sample = |index: usize| {
        let offset = index.min(samples - 1) * 2;
        i32::from(i16::from_le_bytes([pcm[offset], pcm[offset + 1]]))
    };
    for index in 0..output_samples {
        let position = index * 2;
        let left = position / 3;
        let fraction = (position % 3) as i32;
        let interpolated =
            (sample(left) * (3 - fraction) + sample(left + 1) * fraction + 1).div_euclid(3);
        output.extend_from_slice(&(interpolated as i16).to_le_bytes());
    }
    output.resize((output_samples + SAMPLE_RATE) * 2, 0);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_should_interpolate_positive_and_negative_samples_and_append_silence() {
        let recording: Vec<u8> = [-3i16, -2, 4, 5]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();

        let audio = prepare(&recording);
        let samples: Vec<i16> = audio[..12]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect();

        assert_eq!(samples, [-3, -2, 0, 4, 5, 5]);
        assert_eq!(audio.len(), 12 + SAMPLE_RATE * 2);
        assert!(audio[12..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn test_audio_should_reject_invalid_base64_or_partial_samples() {
        assert_eq!(
            decode("??==").unwrap_err().to_string(),
            "Invalid dictation recording."
        );
        assert_eq!(
            decode("AA==").unwrap_err().to_string(),
            "Invalid PCM audio."
        );
        assert_eq!(decode("gP8=").unwrap(), [128, 255]);
    }
}
