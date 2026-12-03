//! Callback-owned programme queue for physical transmitter settling.
use super::voice_catch_up::{QueuedFrame, VoiceCatchUp};
use std::collections::VecDeque;

const FRAMES_PER_MS: usize = super::session::NATIVE_SAMPLE_RATE_HZ as usize / 1_000;
const MAX_QUEUED_PREKEY_FRAMES: usize = 1_000 * FRAMES_PER_MS;
const WARM_FRAMES: usize = 5_000 * FRAMES_PER_MS;

pub(crate) struct Playout {
    settle_frames: usize,
    settled: usize,
    queued: VecDeque<QueuedFrame>,
    awaiting_physical: bool,
    was_physical: bool,
    wait_frames: usize,
    catch_up: VoiceCatchUp,
}

pub(crate) struct Block {
    /// Extend the logical key until the last queued sample reaches the DAC.
    pub hold: bool,
    /// Initial frames for which all physical audio channels must remain silent.
    pub mute_prefix: usize,
}

impl Playout {
    pub fn new(
        milliseconds: i32,
        maximum_frames: usize,
    ) -> Result<Self, std::collections::TryReserveError> {
        let settle_frames = (milliseconds as usize).saturating_mul(FRAMES_PER_MS);
        let mut queued = VecDeque::new();
        if settle_frames != 0 {
            let capacity = settle_frames
                .saturating_add(MAX_QUEUED_PREKEY_FRAMES)
                .saturating_add(maximum_frames);
            queued.try_reserve_exact(capacity)?;
            // Pre-touch the working set for normal rig key-up intervals.
            // A very long configured interval reserves address space without
            // immediately committing its entire virtual allocation.
            for _ in 0..capacity.min(WARM_FRAMES) {
                queued.push_back(QueuedFrame {
                    sample: 0.0,
                    tempo_locked: false,
                });
            }
            queued.clear();
        }
        Ok(Self {
            settle_frames,
            settled: 0,
            queued,
            awaiting_physical: false,
            was_physical: false,
            wait_frames: 0,
            catch_up: VoiceCatchUp::default(),
        })
    }

    pub fn same_timing(&self, other: &Self) -> bool {
        self.settle_frames == other.settle_frames
    }

    pub fn clear(&mut self) {
        self.settled = 0;
        self.queued.clear();
        self.awaiting_physical = false;
        self.was_physical = false;
        self.wait_frames = 0;
        self.catch_up.clear();
    }

    pub fn render(
        &mut self,
        pcm: &mut [f32],
        requested: bool,
        physical: bool,
        admitted: bool,
        preserve_timing: bool,
    ) -> Block {
        let passthrough = Block {
            hold: false,
            mute_prefix: 0,
        };
        if self.settle_frames == 0 {
            return passthrough;
        }
        if !admitted && !requested && !physical {
            self.clear();
            return passthrough;
        }
        if self.was_physical && !physical {
            // Hardware fell before the queued burst finished. Never play its
            // remaining audio during a later transmitter assertion.
            self.clear();
        }
        if requested && admitted {
            self.awaiting_physical = true;
        }
        if !self.awaiting_physical {
            return passthrough;
        }
        let backlog = self.queued.len();
        if physical && self.settled == self.settle_frames && backlog == 0 {
            // The ordinary live callback should not copy or interpolate audio
            // once it has returned to the nominal clock.
            self.catch_up.clear();
            if !requested {
                pcm.fill(0.0);
            }
            return passthrough;
        }
        if requested && admitted {
            let room = self.queued.capacity() - self.queued.len();
            self.queued
                .extend(pcm.iter().copied().take(room).map(|sample| QueuedFrame {
                    sample,
                    tempo_locked: preserve_timing,
                }));
        }
        if !physical {
            if requested {
                self.wait_frames = 0;
            } else {
                self.wait_frames = self.wait_frames.saturating_add(pcm.len());
                if self.wait_frames >= MAX_QUEUED_PREKEY_FRAMES {
                    self.clear();
                }
            }
            pcm.fill(0.0);
            return Block {
                hold: !self.queued.is_empty(),
                mute_prefix: pcm.len(),
            };
        }
        self.was_physical = true;
        let mute_prefix = (self.settle_frames - self.settled).min(pcm.len());
        self.settled += mute_prefix;
        let hold = !self.queued.is_empty();
        pcm[..mute_prefix].fill(0.0);
        // Physical settling applies to all programme. The catch-up may only
        // splice ordinary voice and must leave protected frames at unity tempo.
        let excess = if requested && admitted { backlog } else { 0 };
        let output = &mut pcm[mute_prefix..];
        self.catch_up.render(&mut self.queued, output, excess);
        Block { hold, mute_prefix }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_key_does_not_replay_the_abandoned_programme() {
        let mut playout = Playout::new(1, 48).unwrap();
        let mut pcm = [0.25; 48];
        assert!(playout.render(&mut pcm, true, false, true, false).hold);
        assert!(!playout.render(&mut pcm, false, false, false, false).hold);
        pcm.fill(-0.25);
        assert_eq!(
            playout
                .render(&mut pcm, true, true, true, false)
                .mute_prefix,
            48
        );
        pcm.fill(-0.25);
        assert_eq!(
            playout
                .render(&mut pcm, true, true, true, false)
                .mute_prefix,
            0
        );
        assert_eq!(pcm, [-0.25; 48]);
    }

    #[test]
    fn transmit_settle_delays_protected_samples_without_altering_them() {
        let mut playout = Playout::new(60, 480).unwrap();
        let protected =
            std::array::from_fn::<_, 480, _>(|i| if i % 2 == 0 { 0.875 } else { -0.875 });
        let mut output = Vec::new();
        for block in 0..200 {
            let mut pcm = if block == 20 { protected } else { [0.125; 480] };
            let rendered = playout.render(&mut pcm, true, true, true, block == 20);
            assert_eq!(rendered.mute_prefix, if block < 6 { 480 } else { 0 });
            output.extend(pcm);
        }
        let start = output
            .iter()
            .position(|&sample| sample == protected[0])
            .unwrap();
        assert!(start >= 60 * FRAMES_PER_MS);
        assert_eq!(&output[start..start + protected.len()], &protected);
        assert_eq!(
            output.iter().filter(|sample| sample.abs() > 0.5).count(),
            protected.len()
        );
        assert!(playout.queued.is_empty());
    }

    #[test]
    fn playout_returns_to_nominal_after_recovering_settle_delay() {
        let block = 480;
        let mut playout = Playout::new(750, block).unwrap();
        for _ in 0..75 {
            let mut pcm = [0.25; 480];
            assert_eq!(
                playout
                    .render(&mut pcm, true, true, true, false)
                    .mute_prefix,
                block
            );
            assert_eq!(pcm, [0.0; 480]);
        }
        assert_eq!(playout.queued.len(), 36_000);
        for _ in 0..2_500 {
            let mut pcm = [-0.25; 480];
            assert_eq!(
                playout
                    .render(&mut pcm, true, true, true, false)
                    .mute_prefix,
                0
            );
            assert!(pcm.iter().all(|value| value.abs() <= 0.25));
        }
        assert!(playout.queued.is_empty());
    }
}
