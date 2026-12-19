use std::f64::consts::TAU;
use std::sync::Arc;

use rustfft::{Fft, FftPlanner, num_complex::Complex};

pub(super) const WINDOW_SAMPLES: usize = 30 * 16_000;
pub(super) const STRIDE_SAMPLES: usize = 5 * 16_000;
pub(super) const FEATURE_COUNT: usize = 80;
pub(super) const FRAME_COUNT: usize = 3_000;
const FFT_SIZE: usize = 400;
const FFT_BINS: usize = FFT_SIZE / 2 + 1;

/// Extracts the 30-second log-Mel input expected by the pinned Whisper encoders.
pub(super) struct Features {
    fft: Arc<dyn Fft<f32>>,
    window: [f32; FFT_SIZE],
    filters: Vec<Vec<(usize, f64)>>,
}

impl Features {
    /// Builds the periodic Hann window and normalized Slaney filter bank for Whisper.
    pub fn new() -> Self {
        Self {
            fft: FftPlanner::new().plan_fft_forward(FFT_SIZE),
            window: std::array::from_fn(|index| {
                (0.5 - 0.5 * (TAU * index as f64 / FFT_SIZE as f64).cos()) as f32
            }),
            filters: mel_filters(),
        }
    }

    /// Pads a short excerpt, computes frame energies, and returns feature-major input.
    pub fn extract(&self, audio: &[f32]) -> Vec<f32> {
        let mut features = vec![0.0; FEATURE_COUNT * FRAME_COUNT];
        let mut spectrum = [Complex::default(); FFT_SIZE];
        let mut scratch = vec![Complex::default(); self.fft.get_inplace_scratch_len()];
        let mut max = -10.0_f32;
        for frame in 0..FRAME_COUNT {
            for (index, (bin, window)) in spectrum.iter_mut().zip(self.window).enumerate() {
                let position = (frame * 160 + index) as isize - (FFT_SIZE / 2) as isize;
                let position = reflect(position);
                *bin = Complex::new(
                    audio.get(position).copied().unwrap_or_default() * window,
                    0.0,
                );
            }
            self.fft.process_with_scratch(&mut spectrum, &mut scratch);
            let power: [f32; FFT_BINS] = std::array::from_fn(|index| spectrum[index].norm_sqr());
            for (filter, weights) in self.filters.iter().enumerate() {
                let energy = weights
                    .iter()
                    .map(|(bin, weight)| f64::from(power[*bin]) * weight)
                    .sum::<f64>();
                let log_energy = energy.max(1.0e-10).log10() as f32;
                features[filter * FRAME_COUNT + frame] = log_energy;
                max = max.max(log_energy);
            }
        }
        for energy in &mut features {
            *energy = (energy.max(max - 8.0) + 4.0) / 4.0;
        }
        features
    }
}

/// Mirrors samples around the boundaries of the padded window before computing the FFT.
fn reflect(position: isize) -> usize {
    let last = (WINDOW_SAMPLES - 1) as isize;
    if position > last {
        return (2 * last - position) as usize;
    }
    position.unsigned_abs()
}

/// Places energy-normalized triangular filters over the nonnegative FFT frequencies.
fn mel_filters() -> Vec<Vec<(usize, f64)>> {
    let log_step = 6.4_f64.ln() / 27.0;
    let max_mel = 15.0 + 8.0_f64.ln() / log_step;
    let edges: [f64; FEATURE_COUNT + 2] = std::array::from_fn(|index| {
        let mel = index as f64 * max_mel / (FEATURE_COUNT + 1) as f64;
        if mel < 15.0 {
            mel * 200.0 / 3.0
        } else {
            1_000.0 * ((mel - 15.0) * log_step).exp()
        }
    });
    edges
        .windows(3)
        .map(|edges| {
            let (left, center, right) = (edges[0], edges[1], edges[2]);
            let scale = 2.0 / (right - left);
            (0..FFT_BINS)
                .filter_map(|bin| {
                    let frequency = bin as f64 * 40.0;
                    let weight = ((frequency - left) / (center - left))
                        .min((right - frequency) / (right - center));
                    (weight > 0.0).then_some((bin, weight * scale))
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_features_should_maintain_whisper_floor_for_silence() {
        let features = Features::new().extract(&[0.0]);
        assert_eq!(features.len(), FEATURE_COUNT * FRAME_COUNT);
        assert!(features.iter().all(|energy| *energy == -1.5));
    }
}
