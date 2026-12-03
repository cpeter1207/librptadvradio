//! Remove settling-induced live voice latency without changing the DAC clock.
//! Waveform-similarity splices use the nominal sample rate on both sides of a
//! short overlap. The queue supplies lookahead and the owner serializes access.
use std::collections::VecDeque;

const FRAMES_PER_MS: usize = super::session::NATIVE_SAMPLE_RATE_HZ as usize / 1_000;
const MIN_SKIP: usize = 5 * FRAMES_PER_MS;
const MAX_SKIP: usize = 15 * FRAMES_PER_MS;
const FADE_FRAMES: usize = 4 * FRAMES_PER_MS;
const SEARCH_STEP: usize = 4;
// One frame of delay recovery requires twenty eligible frames at the DAC.
const FRAMES_PER_SKIP: usize = 20;
const MAX_CREDIT: usize = MAX_SKIP * FRAMES_PER_SKIP;

/// Receive subaudible state paired with one programme span.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Subaudible {
    pub ctcss_decoded_index: i8,
    pub dcs_valid: bool,
}

impl Subaudible {
    pub const NONE: Self = Self {
        ctcss_decoded_index: -1,
        dcs_valid: false,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct QueuedFrame {
    /// Normalized programme audio.
    pub sample: f32,
    /// Protect the exact sample and its neighbors from any waveform splice.
    pub tempo_locked: bool,
    pub subaudible: Subaudible,
}

struct Splice {
    skip: usize,
    mixed: usize,
}

#[derive(Default)]
pub(crate) struct VoiceCatchUp {
    credit: usize,
    splice: Option<Splice>,
}

impl VoiceCatchUp {
    /// Forget previous programme at a physical carrier reset or source discard.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Fill a nominal-rate playout span and return (played, extra discarded).
    ///
    /// Supply only the queued excess above the caller's normal playout target.
    /// A splice established in a preceding call can finish in this one. The
    /// caller may append to the queue between calls and must clear this state
    /// before discarding any other queued source frames.
    pub fn render(
        &mut self,
        queue: &mut VecDeque<QueuedFrame>,
        output: &mut [f32],
        mut excess_frames: usize,
    ) -> (usize, usize) {
        if excess_frames == 0 && self.splice.is_none() {
            self.credit = 0;
            let played = queue.len().min(output.len());
            for (out, frame) in output[..played].iter_mut().zip(queue.drain(..played)) {
                *out = frame.sample;
            }
            output[played..].fill(0.0);
            return (played, 0);
        }

        let mut played = 0;
        let mut discarded = 0;
        let output_frames = output.len();
        for out in output {
            let Some(frame) = queue.front().copied() else {
                self.clear();
                *out = 0.0;
                continue;
            };
            if frame.tempo_locked {
                self.clear();
            } else {
                self.credit = if excess_frames != 0 {
                    (self.credit + 1).min(MAX_CREDIT)
                } else {
                    0
                };
                if self.splice.is_none() {
                    let available = queue.len().saturating_sub(output_frames - played);
                    self.start_splice(queue, excess_frames.min(available), frame.subaudible);
                }
            }

            *out = frame.sample;
            let mut skip = 0;
            if let Some(splice) = &mut self.splice {
                // The selected span covers both overlap windows. Between
                // callbacks the caller may append frames, or clear the splice
                // before discarding any frames from the queue.
                let next = queue[splice.skip];
                let weight = splice.mixed as f32 / (FADE_FRAMES - 1) as f32;
                // Convex weights retain the original programme headroom.
                *out = frame.sample * (1.0 - weight) + next.sample * weight;
                splice.mixed += 1;
                if splice.mixed == FADE_FRAMES {
                    skip = splice.skip;
                    self.splice = None;
                }
            }
            queue.pop_front();
            if skip != 0 {
                drop(queue.drain(..skip));
                discarded += skip;
                excess_frames = excess_frames.saturating_sub(skip);
            }
            played += 1;
        }
        (played, discarded)
    }

    fn start_splice(
        &mut self,
        queue: &VecDeque<QueuedFrame>,
        surplus: usize,
        subaudible: Subaudible,
    ) {
        let requested = surplus.min(MAX_SKIP);
        if requested == 0 || self.credit < requested * FRAMES_PER_SKIP {
            return;
        }
        let minimum = requested.min(MIN_SKIP);
        let unlocked = queue
            .iter()
            .take(requested + FADE_FRAMES)
            .take_while(|frame| !frame.tempo_locked && frame.subaudible == subaudible)
            .count();
        let maximum = unlocked.saturating_sub(FADE_FRAMES);
        if maximum < minimum {
            // Do not build up correction across a program timing boundary or
            // search again for every sample leading into that boundary.
            self.credit = 0;
            return;
        }
        let skip = aligned_skip(queue, minimum, maximum);
        self.credit -= skip * FRAMES_PER_SKIP;
        self.splice = Some(Splice { skip, mixed: 0 });
    }
}

fn aligned_skip(queue: &VecDeque<QueuedFrame>, minimum: usize, maximum: usize) -> usize {
    if minimum == maximum {
        return minimum;
    }
    let score = |skip, stride| {
        let (mut first, mut second, mut dot) = (0.0, 0.0, 0.0);
        for index in (0..FADE_FRAMES).step_by(stride) {
            let a = queue[index].sample;
            let b = queue[index + skip].sample;
            first += a * a;
            second += b * b;
            dot += a * b;
        }
        let energy = first * second;
        if energy > 0.0 {
            dot * dot.abs() / energy
        } else if first == 0.0 && second == 0.0 {
            1.0
        } else {
            0.0
        }
    };
    let coarse = (minimum..=maximum)
        .step_by(SEARCH_STEP)
        .chain(std::iter::once(maximum))
        .map(|skip| (skip, score(skip, SEARCH_STEP)))
        .max_by(|left, right| left.1.total_cmp(&right.1))
        .expect("checked splice interval")
        .0;
    let neighborhood = (coarse.saturating_sub(SEARCH_STEP - 1).max(minimum))
        ..=(coarse + SEARCH_STEP - 1).min(maximum);
    neighborhood
        .map(|skip| (skip, score(skip, 1)))
        .max_by(|left, right| left.1.total_cmp(&right.1))
        .expect("coarse candidate in range")
        .0
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    const RATE: usize = super::super::session::NATIVE_SAMPLE_RATE_HZ as usize;

    fn live(sample: f32) -> QueuedFrame {
        QueuedFrame {
            sample,
            tempo_locked: false,
            subaudible: Subaudible::NONE,
        }
    }

    fn locked(sample: f32) -> QueuedFrame {
        QueuedFrame {
            sample,
            tempo_locked: true,
            subaudible: Subaudible::NONE,
        }
    }

    fn waveform(index: usize, period: usize) -> f32 {
        (TAU * (index % period) as f32 / period as f32).sin()
    }

    #[test]
    fn catch_up_finishes_an_overlap_when_the_source_unkeys() {
        let mut queued = VecDeque::from(vec![live(0.25); MIN_SKIP + FADE_FRAMES]);
        let mut catch_up = VoiceCatchUp {
            credit: MAX_CREDIT,
            ..Default::default()
        };
        let mut first = [0.0; FADE_FRAMES / 2];
        assert_eq!(
            catch_up.render(&mut queued, &mut first, MIN_SKIP),
            (first.len(), 0)
        );
        let mut last = [0.0; FADE_FRAMES / 2];
        assert_eq!(
            catch_up.render(&mut queued, &mut last, 0),
            (last.len(), MIN_SKIP)
        );
        assert!(queued.is_empty());
        assert!(first.iter().chain(&last).all(|sample| *sample == 0.25));
    }

    #[test]
    fn catch_up_does_not_splice_across_a_tone_change_or_protected_span() {
        let mut new_tone = live(-0.5);
        new_tone.subaudible.ctcss_decoded_index = 4;
        for incoming in [new_tone, locked(-0.5)] {
            let mut queued: VecDeque<_> = std::iter::repeat_n(live(0.25), FADE_FRAMES)
                .chain(std::iter::repeat_n(incoming, MAX_SKIP + FADE_FRAMES))
                .collect();
            let mut catch_up = VoiceCatchUp {
                credit: MAX_CREDIT,
                ..Default::default()
            };
            let mut first = [0.0; FADE_FRAMES];
            assert_eq!(
                catch_up.render(&mut queued, &mut first, MAX_SKIP),
                (first.len(), 0)
            );
            assert_eq!(first, [0.25; FADE_FRAMES]);
            assert_eq!(queued.front().unwrap().sample, incoming.sample);
            assert_eq!(queued.front().unwrap().tempo_locked, incoming.tempo_locked);
        }
    }

    #[test]
    fn alignment_ranks_silence_in_both_overlap_windows() {
        let minimum = MIN_SKIP;
        let maximum = MAX_SKIP;
        let mut queued = VecDeque::from(vec![live(0.0); maximum + FADE_FRAMES]);
        assert_eq!(aligned_skip(&queued, minimum, maximum), maximum);
        // For each orientation a silent window can't align to non-silence.
        for frame in queued.iter_mut().take(FADE_FRAMES) {
            frame.sample = 0.25;
        }
        assert_eq!(aligned_skip(&queued, minimum, maximum), maximum);
        for (index, frame) in queued.iter_mut().enumerate() {
            frame.sample = if index < minimum { 0.0 } else { 0.25 };
        }
        assert_eq!(aligned_skip(&queued, minimum, maximum), maximum);
    }

    #[test]
    fn settles_voice_latency_without_shifting_pitch() {
        let frames = 480;
        let delay = 750 * RATE / 1000;
        let mut source = 0..;
        let mut pcm: VecDeque<_> = source
            .by_ref()
            .take(delay)
            .map(|index| live(0.9 * waveform(index, RATE / 200)))
            .collect();
        let mut catch_up = VoiceCatchUp::default();
        let mut block = [0.0; 480];
        let mut output = Vec::new();
        let mut dropped = 0;
        for _ in 0..400 {
            let excess = pcm.len();
            pcm.extend(
                source
                    .by_ref()
                    .take(frames)
                    .map(|index| live(0.9 * waveform(index, RATE / 200))),
            );
            let (played, discarded) = catch_up.render(&mut pcm, &mut block, excess);
            assert_eq!(played, frames);
            dropped += discarded;
            output.extend(block);
        }
        assert_eq!(pcm.len(), delay - dropped);
        assert!((9_000..=9_600).contains(&dropped), "{dropped}");
        let positive_crossings = output
            .windows(2)
            .filter(|sample| sample[0] <= 0.0 && sample[1] > 0.0)
            .count();
        assert!(
            (799..=801).contains(&positive_crossings),
            "{positive_crossings}"
        );
        assert!(
            output
                .windows(2)
                .all(|sample| (sample[1] - sample[0]).abs() < 0.025)
        );
    }

    #[test]
    fn consumes_protected_samples_once_without_splicing_across_them() {
        let telemetry: Vec<_> = (0..4_113).map(|i| 0.6 + i as f32 / 100_000.0).collect();
        let mut pcm: VecDeque<_> = std::iter::repeat_n(live(-0.2), 19_285)
            .chain(telemetry.iter().copied().map(locked))
            .chain(std::iter::repeat_n(live(-0.2), 19_285))
            .collect();
        let mut output = Vec::new();
        let mut block = [0.0; 113];
        let mut catch_up = VoiceCatchUp::default();
        let mut discarded = 0;
        let mut played = 0;
        while !pcm.is_empty() {
            let excess = 30_000_usize.saturating_sub(discarded);
            let (samples, removed) = catch_up.render(&mut pcm, &mut block, excess);
            played += samples;
            discarded += removed;
            output.extend_from_slice(&block[..samples]);
        }
        assert!(discarded > 0);
        assert_eq!(played + discarded, 2 * 19_285 + telemetry.len());
        let actual: Vec<_> = output
            .iter()
            .copied()
            .filter(|sample| *sample > 0.5)
            .collect();
        assert_eq!(actual, telemetry);
    }

    #[test]
    fn catch_up_returns_to_nominal_and_keeps_am_peaks_bounded() {
        let mut source = 0..;
        let amplitude_modulated = |index| {
            live((0.66 + 0.32 * waveform(index, RATE / 100)) * waveform(index, RATE / 2_000))
        };
        let delay = 750 * RATE / 1000;
        let mut pcm: VecDeque<_> = source
            .by_ref()
            .take(delay)
            .map(amplitude_modulated)
            .collect();
        let mut catch_up = VoiceCatchUp::default();
        let mut block = [0.0; 480];
        let mut discarded = 0;
        for _ in 0..2_000 {
            let excess = pcm.len();
            pcm.extend(source.by_ref().take(block.len()).map(amplitude_modulated));
            let (played, removed) = catch_up.render(&mut pcm, &mut block, excess);
            discarded += removed;
            assert_eq!(played, block.len());
            assert!(
                block
                    .iter()
                    .all(|value| value.is_finite() && value.abs() <= 0.980001)
            );
        }
        assert_eq!(discarded, delay);
        assert!(pcm.is_empty());
        let first = source.next().unwrap();
        pcm.extend((first..first + block.len()).map(amplitude_modulated));
        assert_eq!(catch_up.render(&mut pcm, &mut block, 0), (480, 0));
        for (offset, sample) in block.into_iter().enumerate() {
            assert_eq!(sample, amplitude_modulated(first + offset).sample);
        }
    }

    #[test]
    fn unfinished_overlap_is_independent_of_callback_partition() {
        let render = |partition: usize| {
            let mut pcm: VecDeque<_> = (0..70_000)
                .map(|index| live(waveform(index, 317)))
                .collect();
            let mut output = vec![0.0; 55_000];
            let mut catch_up = VoiceCatchUp::default();
            let mut removed = 0;
            for chunk in output.chunks_mut(partition) {
                removed += catch_up.render(&mut pcm, chunk, 15_000 - removed).1;
            }
            (output, removed)
        };
        let whole = render(55_000);
        assert!(whole.1 > 0);
        assert_eq!(render(113), whole);
        assert_eq!(render(1_057), whole);
    }

    #[test]
    fn clearing_forgets_pending_work_and_locked_samples_remain_bit_exact() {
        let mut pcm: VecDeque<_> = (0..2_000).map(|_| locked(-0.0)).collect();
        let mut catch_up = VoiceCatchUp::default();
        let mut output = [0.7; 960];
        assert_eq!(catch_up.render(&mut pcm, &mut output, 1_000), (960, 0));
        assert!(
            output
                .iter()
                .all(|sample| sample.to_bits() == (-0.0_f32).to_bits())
        );
        catch_up.clear();
        pcm.clear();
        assert_eq!(catch_up.render(&mut pcm, &mut output, 0), (0, 0));
        assert!(output.iter().all(|sample| sample.to_bits() == 0));
    }
}
