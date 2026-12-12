//! Single-tone qualification on unclipped discriminator baseband.

use std::f64::consts::TAU;

const RATE: f64 = 8_000.0;
const WINDOW: usize = 2_560;
const STEP: usize = 160;
// Keep the input threshold proportional to the configured decoder gain.
const DECODER_PEAK: f32 = 0.013;
const SIDE_POWER_RATIO: f32 = 1.05 * 1.05;
const MAX_MASKED_STEPS: u8 = 10;
const MASKED_RMS_RATIO: f32 = 0.8;
const PHASE_RMS_RATIO: f32 = 0.8;
const REVERSE_POWER_RATIO: f32 = 1.5 * 1.5;

// The released decoder's mask uses this standard tone order.
const TONES: [f64; crate::ctcss_client::TONE_COUNT] = [
    67.0, 71.9, 74.4, 77.0, 79.7, 82.5, 85.4, 88.5, 91.5, 94.8, 97.4, 100.0, 103.5, 107.2, 110.9,
    114.8, 118.8, 123.0, 127.3, 131.8, 136.5, 141.3, 146.2, 151.4, 156.7, 162.2, 167.9, 173.8,
    179.9, 186.2, 192.8, 203.5, 210.7, 218.1, 225.7, 233.6, 241.8, 250.3,
];

pub(crate) struct SingleTone {
    index: i16,
    coefficients: Box<[WindowSample]>,
    phase_coefficients: [[f32; 2]; STEP],
    phase_advance: [f32; 2],
    history: Box<[f32]>,
    next: usize,
    filled: usize,
    qualified: bool,
    confirmed_power: f32,
    masked_steps: u8,
    recent_phases: [Option<[f32; 2]>; 2],
}

struct WindowSample {
    projections: [[f32; 2]; 3],
    weight: f32,
}

enum Evidence {
    Confirmed(f32),
    Masked,
    Rejected,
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
        let normalization = 1.0 / (0..WINDOW).map(window).sum::<f64>();
        let oscillator = |frequency: f64, sample: usize, amplitude: f64| {
            let (sin, cos) = (TAU * frequency * sample as f64 / RATE).sin_cos();
            [(amplitude * sin) as f32, (amplitude * cos) as f32]
        };
        let coefficients = (0..WINDOW)
            .map(|i| {
                let weight = window(i) * normalization;
                WindowSample {
                    projections: frequencies
                        .map(|frequency| oscillator(frequency, i, 2.0 * weight)),
                    weight: weight as f32,
                }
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
            confirmed_power: 0.0,
            masked_steps: 0,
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
        self.confirmed_power = 0.0;
        self.masked_steps = 0;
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
                    self.qualify(minimum);
                }
            }
        }
        self.decoded()
    }

    fn qualify(&mut self, minimum: f32) {
        match self.evidence(minimum) {
            Evidence::Confirmed(power) => {
                self.qualified = true;
                self.confirmed_power = power;
                self.masked_steps = 0;
            }
            Evidence::Masked if self.qualified && self.masked_steps < MAX_MASKED_STEPS => {
                self.masked_steps += 1;
            }
            Evidence::Masked | Evidence::Rejected => {
                self.qualified = false;
                self.confirmed_power = 0.0;
                self.masked_steps = 0;
            }
        }
    }

    fn evidence(&self, minimum: f32) -> Evidence {
        let mut projections = [[0.0; 2]; 3];
        let mut energy = 0.0;
        for (&sample, coefficients) in self.history[self.next..]
            .iter()
            .chain(&self.history[..self.next])
            .zip(self.coefficients.iter())
        {
            energy += sample * sample * coefficients.weight;
            for (projection, [re, im]) in projections.iter_mut().zip(coefficients.projections) {
                projection[0] += sample * re;
                projection[1] += sample * im;
            }
        }
        let [target, lower, upper] = projections.map(|[re, im]| re * re + im * im);
        let side = lower.max(upper);
        if target < minimum * minimum {
            Evidence::Rejected
        } else if target >= SIDE_POWER_RATIO * side {
            Evidence::Confirmed(target)
        } else if energy > MASKED_RMS_RATIO * MASKED_RMS_RATIO * side.max(self.confirmed_power) {
            // A clean tone has RMS near 0.707 of its peak. Require extra energy relative to both
            // the side bin and the accepted tone, including when a wrong tone is outside the bins.
            // This can only retain an acquired tone briefly, and never opens the receiver.
            Evidence::Masked
        } else {
            Evidence::Rejected
        }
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
        let current = (power >= minimum * minimum
            && energy <= PHASE_RMS_RATIO * PHASE_RMS_RATIO * STEP as f32 * power)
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
                let old_power = old_re * old_re + old_im * old_im;
                let dot = old_re * expected[0] + old_im * expected[1];
                // A much louder apparent tone can be speech, not a phase reversal of the same tone.
                power.max(old_power) <= REVERSE_POWER_RATIO * self.confirmed_power
                    && power.min(old_power) * REVERSE_POWER_RATIO >= self.confirmed_power
                    && dot <= -0.4 * (power * old_power).sqrt()
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAIN_36_DB_Q8: i32 = 16_153;

    fn run_mixed_signal(frequency: f64, peak: f64, phase: f64, blocks: usize, ramp_ms: f64) {
        let mut detector = SingleTone::new(1 << 11).unwrap();
        for block in 0..48 {
            let samples: [f32; STEP] = std::array::from_fn(|i| {
                let time = (block * STEP + i) as f64 / RATE;
                let tone = 0.0034 * (TAU * 100.0 * time).sin();
                let voiced = if (25..25 + blocks).contains(&block) {
                    let from_onset = time - 0.5;
                    let ramp_position = (from_onset * 1000.0 / ramp_ms).min(1.0);
                    let envelope = 0.5 - 0.5 * (0.5 * TAU * ramp_position).cos();
                    peak * envelope * (TAU * frequency * time + phase).sin()
                } else {
                    0.0
                };
                (tone + voiced) as f32
            });
            let decoded = detector.observe(&samples, true, GAIN_36_DB_Q8);
            if block >= 24 {
                assert_eq!(decoded, 11, "block {block}, {frequency} Hz voice");
            }
        }
    }

    #[test]
    fn acquired_tone_stays_qualified_through_a_strong_voice_onset_and_release() {
        run_mixed_signal(150.0, 0.42, 0.0, 18, 20.0);
    }

    #[test]
    fn louder_near_band_voice_does_not_look_like_a_reverse_burst() {
        run_mixed_signal(115.0, 0.02, 0.75 * TAU, 3, 4.0);
        run_mixed_signal(110.0, 0.01, 5.0 * TAU / 12.0, 3, 4.0);
    }

    #[test]
    fn adjacent_tone_releases_and_cannot_reopen_even_with_interference() {
        for (index, adjacent, interference, maximum_steps) in
            [(11, 10, 0.0, 9), (11, 10, 0.15, 19), (28, 29, 0.0, 7)]
        {
            let tone = TONES[index];
            let mut detector = SingleTone::new(1 << index).unwrap();
            let mut first_closed = None;
            for block in 0..60 {
                let samples: [f32; STEP] = std::array::from_fn(|i| {
                    let time = (block * STEP + i) as f64 / RATE;
                    let qualified = block < 25;
                    let tone_cycles = if qualified {
                        tone * time
                    } else {
                        tone * 0.5 + TONES[adjacent] * (time - 0.5)
                    };
                    let masking = if qualified {
                        0.0
                    } else {
                        interference * (TAU * 941.0 * time).sin()
                    };
                    (0.0034 * (TAU * tone_cycles).sin() + masking) as f32
                });
                let decoded = detector.observe(&samples, true, GAIN_36_DB_Q8);
                if block == 24 {
                    assert_eq!(decoded, index as i16);
                } else if block >= 25 {
                    if decoded == -1 {
                        first_closed.get_or_insert(block - 25 + 1);
                    }
                    if first_closed.is_some() {
                        assert_eq!(decoded, -1);
                    }
                }
            }
            assert!(first_closed.is_some_and(|steps| steps <= maximum_steps));
        }
    }

    #[test]
    fn gain_update_admits_weak_tone_and_carrier_loss_resets_it() {
        assert!(SingleTone::new(0).is_none());
        assert!(SingleTone::new(3).is_none());
        assert!(SingleTone::new(1 << 63).is_none());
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
        assert_eq!(detector.observe(&quiet, true, high_gain), 11);
        assert_eq!(detector.observe(&quiet[..STEP], true, 0), -1);
        assert_eq!(detector.observe(&quiet[..STEP], true, high_gain), -1);
    }

    #[test]
    fn weak_phase_reversal_does_not_displace_the_confirmed_tone() {
        let mut detector = SingleTone::new(1 << 11).unwrap();
        let tone: [f32; WINDOW] =
            std::array::from_fn(|i| (0.0034 * (TAU * 100.0 * i as f64 / RATE).sin()) as f32);
        assert_eq!(detector.observe(&tone, true, GAIN_36_DB_Q8), 11);
        let weak_reverse: [f32; STEP] = std::array::from_fn(|i| -0.3 * tone[i]);
        assert_eq!(detector.observe(&weak_reverse, true, GAIN_36_DB_Q8), 11);
    }
}
