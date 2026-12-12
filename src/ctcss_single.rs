//! Single-tone qualification on unclipped discriminator baseband.

use std::f64::consts::TAU;

const RATE: f64 = 8_000.0;
const WINDOW: usize = 2_560;
const STEP: usize = 160;
// Keep the input threshold proportional to the configured decoder gain.
const DECODER_PEAK: f32 = 0.013;
const SIDE_POWER_RATIO: f32 = 1.05 * 1.05;

// The released decoder's mask uses this standard tone order.
const TONES: [f64; crate::ctcss_client::TONE_COUNT] = [
    67.0, 71.9, 74.4, 77.0, 79.7, 82.5, 85.4, 88.5, 91.5, 94.8, 97.4, 100.0, 103.5, 107.2, 110.9,
    114.8, 118.8, 123.0, 127.3, 131.8, 136.5, 141.3, 146.2, 151.4, 156.7, 162.2, 167.9, 173.8,
    179.9, 186.2, 192.8, 203.5, 210.7, 218.1, 225.7, 233.6, 241.8, 250.3,
];

pub(crate) struct SingleTone {
    index: i16,
    coefficients: Box<[[[f32; 2]; 3]]>,
    phase_coefficients: [[f32; 2]; STEP],
    phase_advance: [f32; 2],
    history: Box<[f32]>,
    next: usize,
    filled: usize,
    qualified: bool,
    recent_phases: [Option<[f32; 2]>; 2],
}

impl SingleTone {
    pub(crate) fn new(tone_mask: u64) -> Option<Self> {
        if tone_mask.count_ones() != 1 {
            return None;
        }
        let index = tone_mask.trailing_zeros() as usize;
        let &tone = TONES.get(index)?;
        let lower = index.checked_sub(1).map_or(tone - 3.5, |i| TONES[i]);
        let upper = TONES.get(index + 1).copied().unwrap_or(tone + 3.5);
        let frequencies = [tone, lower.max(tone - 3.5), upper.min(tone + 3.5)];
        let window = |i: usize| {
            let angle = TAU * i as f64 / (WINDOW - 1) as f64;
            0.35875 - 0.48829 * angle.cos() + 0.14128 * (2.0 * angle).cos()
                - 0.01168 * (3.0 * angle).cos()
        };
        let normalization = 2.0 / (0..WINDOW).map(window).sum::<f64>();
        let oscillator = |frequency: f64, sample: usize, amplitude: f64| {
            let (sin, cos) = (TAU * frequency * sample as f64 / RATE).sin_cos();
            [(amplitude * sin) as f32, (amplitude * cos) as f32]
        };
        let coefficients = (0..WINDOW)
            .map(|i| {
                frequencies.map(|frequency| oscillator(frequency, i, window(i) * normalization))
            })
            .collect();
        let [sin, cos] = oscillator(tone, STEP, 1.0);
        Some(Self {
            index: index as i16,
            coefficients,
            phase_coefficients: std::array::from_fn(|i| oscillator(tone, i, 2.0 / STEP as f64)),
            phase_advance: [cos, sin],
            history: vec![0.0; WINDOW].into_boxed_slice(),
            next: 0,
            filled: 0,
            qualified: false,
            recent_phases: [None; 2],
        })
    }

    pub(crate) fn decoded(&self) -> i16 {
        if self.qualified { self.index } else { -1 }
    }

    fn reset(&mut self) {
        self.next = 0;
        self.filled = 0;
        self.qualified = false;
        self.recent_phases = [None; 2];
    }

    pub(crate) fn observe(&mut self, samples: &[f32], carrier: bool, gain_q8: i32) -> i16 {
        if !carrier || gain_q8 == 0 {
            self.reset();
            return -1;
        }
        let minimum = DECODER_PEAK * 256.0 / gain_q8 as f32;
        for &sample in samples {
            self.history[self.next] = sample;
            self.next = (self.next + 1) % WINDOW;
            self.filled = WINDOW.min(self.filled + 1);
            if self.next % STEP == 0 {
                if self.reverse_burst(minimum) {
                    self.reset();
                } else if self.filled == WINDOW {
                    self.qualified = self.matches_tone(minimum);
                }
            }
        }
        self.decoded()
    }

    fn matches_tone(&self, minimum: f32) -> bool {
        let mut projections = [[0.0; 2]; 3];
        for (&sample, coefficients) in self.history[self.next..]
            .iter()
            .chain(&self.history[..self.next])
            .zip(self.coefficients.iter())
        {
            for (projection, [re, im]) in projections.iter_mut().zip(coefficients) {
                projection[0] += sample * re;
                projection[1] += sample * im;
            }
        }
        let [target, lower, upper] = projections.map(|[re, im]| re * re + im * im);
        target >= minimum * minimum && target >= SIDE_POWER_RATIO * lower.max(upper)
    }

    fn reverse_burst(&mut self, minimum: f32) -> bool {
        let start = (self.next + WINDOW - STEP) % WINDOW;
        let (mut re, mut im, mut energy) = (0.0, 0.0, 0.0);
        for (&sample, [target_re, target_im]) in self.history[start..start + STEP]
            .iter()
            .zip(&self.phase_coefficients)
        {
            re += sample * target_re;
            im += sample * target_im;
            energy += sample * sample;
        }
        let power = re * re + im * im;
        // Compare phases only when this short span is predominantly the tone.
        let current = (power >= minimum * minimum && energy <= 0.81 * STEP as f32 * power)
            .then_some([re, im]);
        let previous = self.recent_phases;
        self.recent_phases = [current, previous[0]];
        let Some(mut expected) = current.filter(|_| self.qualified) else {
            return false;
        };
        let [cos, sin] = self.phase_advance;
        // A reversal inside a span can split the phase step across two estimates.
        previous.into_iter().any(|prior| {
            let [re, im] = expected;
            expected = [cos * re + sin * im, cos * im - sin * re];
            prior.is_some_and(|[old_re, old_im]| {
                let dot = old_re * expected[0] + old_im * expected[1];
                dot <= -0.4 * (power * (old_re * old_re + old_im * old_im)).sqrt()
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_update_admits_weak_tone_and_carrier_loss_resets_it() {
        let mut detector = SingleTone::new(1 << 11).unwrap();
        let signal = |frequency: f64| -> [f32; WINDOW] {
            std::array::from_fn(|i| (0.00058 * (TAU * frequency * i as f64 / RATE).sin()) as f32)
        };
        let quiet = signal(100.0);
        let high_gain = (256.0 * 10.0_f64.powf(42.0 / 20.0)).round() as i32;
        assert_eq!(detector.observe(&quiet, true, 256), -1);
        assert_eq!(detector.observe(&quiet[..STEP], true, high_gain), 11);
        assert_eq!(detector.observe(&quiet[..STEP], false, high_gain), -1);
        assert_eq!(detector.observe(&signal(97.4), true, high_gain), -1);
        assert_eq!(detector.observe(&[0.0; WINDOW], true, high_gain), -1);
    }
}
