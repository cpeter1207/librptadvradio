//! Callback-owned programme queue for physical transmitter settling.
use super::voice_catch_up::{QueuedFrame, Subaudible, VoiceCatchUp};
use std::collections::VecDeque;

const FRAMES_PER_MS: usize = super::session::NATIVE_SAMPLE_RATE_HZ as usize / 1_000;
const MAX_QUEUED_PREKEY_FRAMES: usize = 1_000 * FRAMES_PER_MS;
const WARM_FRAMES: usize = 5_000 * FRAMES_PER_MS;

pub(crate) struct Playout {
    requires_ptt: bool,
    settle_frames: usize,
    grace_frames: u64,
    unkeyed_frames: u64,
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
    /// Tone state of the oldest queued programme, or of the live span when idle.
    pub subaudible: Subaudible,
}

impl Playout {
    pub fn new(
        milliseconds: i32,
        grace_ms: u64,
        maximum_frames: usize,
        requires_ptt: bool,
    ) -> Result<Self, std::collections::TryReserveError> {
        let settle_frames = (milliseconds as usize).saturating_mul(FRAMES_PER_MS);
        let mut queued = VecDeque::new();
        // Even with no extra settle delay, a keyed route can receive programme
        // before the actuator confirms PTT. Reserve that span outside render.
        if requires_ptt {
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
                    subaudible: Subaudible::NONE,
                });
            }
            queued.clear();
        }
        Ok(Self {
            requires_ptt,
            settle_frames,
            grace_frames: grace_ms.saturating_mul(FRAMES_PER_MS as u64),
            unkeyed_frames: u64::MAX,
            settled: 0,
            queued,
            awaiting_physical: false,
            was_physical: false,
            wait_frames: 0,
            catch_up: VoiceCatchUp::default(),
        })
    }

    /// A grace-only update keeps the programme. Swap in the prepared queue
    /// when the delay or keying requirement changes, retaining PTT history.
    pub fn update_from(&mut self, next: &mut Self) {
        if self.settle_frames == next.settle_frames && self.requires_ptt == next.requires_ptt {
            self.grace_frames = next.grace_frames;
        } else {
            next.unkeyed_frames = self.unkeyed_frames;
            next.was_physical = self.was_physical;
            std::mem::swap(self, next);
        }
    }

    pub fn clear(&mut self) {
        self.clear_queue();
        self.unkeyed_frames = u64::MAX;
        self.was_physical = false;
    }

    fn clear_queue(&mut self) {
        self.settled = 0;
        self.queued.clear();
        self.awaiting_physical = false;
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
        subaudible: Subaudible,
    ) -> Block {
        let passthrough = Block {
            hold: false,
            mute_prefix: 0,
            subaudible,
        };
        let was_physical = std::mem::replace(&mut self.was_physical, physical);
        if physical {
            if !was_physical && self.unkeyed_frames < self.grace_frames {
                self.settled = self.settle_frames;
            }
            self.unkeyed_frames = 0;
        } else {
            self.unkeyed_frames = self.unkeyed_frames.saturating_add(pcm.len() as u64);
        }
        if !self.requires_ptt {
            return passthrough;
        }
        if !physical && (was_physical || (!admitted && !requested)) {
            // Hardware dropped or an inhibited request was canceled. Never
            // play the abandoned audio during a later transmitter assertion.
            self.clear_queue();
        }
        if !admitted {
            // Remember actual PTT edges, but a held callback cannot deliver a
            // DAC span or consume any of the queued programme or settle time.
            pcm.fill(0.0);
            return Block {
                hold: !self.queued.is_empty(),
                mute_prefix: pcm.len(),
                subaudible: self
                    .queued
                    .front()
                    .map_or(subaudible, |frame| frame.subaudible),
            };
        }
        if requested {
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
        if requested {
            let room = self.queued.capacity() - self.queued.len();
            self.queued
                .extend(pcm.iter().copied().take(room).map(|sample| QueuedFrame {
                    sample,
                    tempo_locked: preserve_timing,
                    subaudible,
                }));
        }
        let subaudible = self
            .queued
            .front()
            .map_or(subaudible, |frame| frame.subaudible);
        if !physical {
            if requested {
                self.wait_frames = 0;
            } else {
                self.wait_frames = self.wait_frames.saturating_add(pcm.len());
                if self.wait_frames >= MAX_QUEUED_PREKEY_FRAMES {
                    self.clear_queue();
                }
            }
            pcm.fill(0.0);
            return Block {
                hold: !self.queued.is_empty(),
                mute_prefix: pcm.len(),
                subaudible,
            };
        }
        let mute_prefix = (self.settle_frames - self.settled).min(pcm.len());
        self.settled += mute_prefix;
        let hold = !self.queued.is_empty();
        pcm[..mute_prefix].fill(0.0);
        // Physical settling applies to all programme. The catch-up may only
        // splice ordinary voice and must leave protected frames at unity tempo.
        let excess = if requested { backlog } else { 0 };
        let output = &mut pcm[mute_prefix..];
        self.catch_up.render(&mut self.queued, output, excess);
        Block {
            hold,
            mute_prefix,
            subaudible,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn settle_grace_uses_the_physical_unkey_interval() {
        for (grace_ms, unkeyed_frames, expected_mute) in [
            (2, 2 * FRAMES_PER_MS - 1, 0),
            (2, 2 * FRAMES_PER_MS, FRAMES_PER_MS),
            (2, 2 * FRAMES_PER_MS + 1, FRAMES_PER_MS),
            (0, 1, FRAMES_PER_MS),
        ] {
            let mut playout = Playout::new(3, grace_ms, 3 * FRAMES_PER_MS, true).unwrap();
            let mut pcm = [0.25; FRAMES_PER_MS];
            assert_eq!(
                playout
                    .render(&mut pcm, true, true, true, true, Subaudible::NONE)
                    .mute_prefix,
                FRAMES_PER_MS,
            );
            // A logical release while the hardware remains keyed still settles.
            assert_eq!(
                playout
                    .render(&mut pcm, false, true, true, true, Subaudible::NONE)
                    .mute_prefix,
                FRAMES_PER_MS,
            );
            let mut idle = vec![0.0; unkeyed_frames];
            playout.render(&mut idle, false, false, false, false, Subaudible::NONE);
            pcm.fill(-0.25);
            assert_eq!(
                playout
                    .render(&mut pcm, true, true, true, true, Subaudible::NONE)
                    .mute_prefix,
                expected_mute,
                "grace {grace_ms} ms, unkeyed {unkeyed_frames} frames",
            );
            if expected_mute == 0 {
                assert_eq!(pcm, [-0.25; FRAMES_PER_MS]);
            }
        }
    }

    #[test]
    fn switching_to_speaker_drops_the_unconfirmed_rf_programme() {
        let mut active = Playout::new(0, 0, 48, true).unwrap();
        let mut speaker = Playout::new(0, 0, 48, false).unwrap();
        let mut pcm = [0.25; 48];
        let waiting = active.render(&mut pcm, true, false, true, true, Subaudible::NONE);
        assert!(waiting.hold);
        assert_eq!(pcm, [0.0; 48]);

        active.update_from(&mut speaker);
        pcm.fill(-0.25);
        let live = active.render(&mut pcm, true, false, true, true, Subaudible::NONE);
        assert!(!live.hold);
        assert_eq!(pcm, [-0.25; 48]);

        let mut radio = Playout::new(0, 0, 48, true).unwrap();
        active.update_from(&mut radio);
        let idle = active.render(&mut pcm, false, true, true, true, Subaudible::NONE);
        assert!(!idle.hold);
        let requested = active.render(&mut pcm, true, false, true, true, Subaudible::NONE);
        assert!(requested.hold);
        assert_eq!(pcm, [0.0; 48]);
    }

    #[test]
    fn warm_rekey_buffers_programme_until_physical_key() {
        let mut playout = Playout::new(1, 10_000, FRAMES_PER_MS, true).unwrap();
        let mut pcm = [0.25; FRAMES_PER_MS];
        playout.render(&mut pcm, true, true, true, true, Subaudible::NONE);
        pcm.fill(-0.25);
        let prekey = playout.render(&mut pcm, true, false, true, true, Subaudible::NONE);
        assert!(prekey.hold);
        assert_eq!(pcm, [0.0; FRAMES_PER_MS]);
        let held_key = playout.render(&mut pcm, false, true, false, false, Subaudible::NONE);
        assert!(held_key.hold);
        assert_eq!(held_key.mute_prefix, FRAMES_PER_MS);
        assert_eq!(pcm, [0.0; FRAMES_PER_MS]);
        let rekey = playout.render(&mut pcm, false, true, true, false, Subaudible::NONE);
        assert_eq!(rekey.mute_prefix, 0);
        assert_eq!(pcm, [-0.25; FRAMES_PER_MS]);
    }

    #[test]
    fn canceled_key_does_not_replay_the_abandoned_programme() {
        let mut playout = Playout::new(1, 0, 48, true).unwrap();
        let mut pcm = [0.25; 48];
        assert!(
            playout
                .render(&mut pcm, true, false, true, false, Subaudible::NONE)
                .hold
        );
        assert!(
            !playout
                .render(&mut pcm, false, false, false, false, Subaudible::NONE)
                .hold
        );
        pcm.fill(-0.25);
        assert_eq!(
            playout
                .render(&mut pcm, true, true, true, false, Subaudible::NONE)
                .mute_prefix,
            48
        );
        pcm.fill(-0.25);
        assert_eq!(
            playout
                .render(&mut pcm, true, true, true, false, Subaudible::NONE)
                .mute_prefix,
            0
        );
        assert_eq!(pcm, [-0.25; 48]);
    }

    #[test]
    fn expired_prekey_wait_discards_audio_before_a_late_hardware_edge() {
        let mut playout = Playout::new(1, 0, FRAMES_PER_MS, true).unwrap();
        let mut pcm = [0.25; FRAMES_PER_MS];
        assert!(
            playout
                .render(&mut pcm, true, false, true, true, Subaudible::NONE)
                .hold
        );
        assert!(
            playout
                .render(&mut pcm, true, false, false, true, Subaudible::NONE)
                .hold
        );
        for waited in 1..=1_000 {
            let block = playout.render(&mut pcm, false, false, true, false, Subaudible::NONE);
            assert_eq!(pcm, [0.0; FRAMES_PER_MS]);
            assert_eq!(block.hold, waited < 1_000);
        }
        let block = playout.render(&mut pcm, false, true, true, false, Subaudible::NONE);
        assert!(!block.hold);
        assert_eq!(block.mute_prefix, 0);
        assert_eq!(pcm, [0.0; FRAMES_PER_MS]);
    }

    #[test]
    fn physical_key_loss_drops_delayed_audio_instead_of_replaying_on_rekey() {
        let mut playout = Playout::new(1, 0, FRAMES_PER_MS, true).unwrap();
        let mut pcm = [0.25; FRAMES_PER_MS];
        assert!(
            playout
                .render(&mut pcm, true, true, true, true, Subaudible::NONE)
                .hold
        );
        assert!(
            !playout
                .render(&mut pcm, false, false, true, false, Subaudible::NONE)
                .hold
        );
        pcm.fill(-0.25);
        let settling = playout.render(&mut pcm, true, true, true, true, Subaudible::NONE);
        assert_eq!(settling.mute_prefix, FRAMES_PER_MS);
        playout.render(&mut pcm, false, true, true, false, Subaudible::NONE);
        assert_eq!(pcm, [-0.25; FRAMES_PER_MS]);
    }

    #[test]
    fn transmit_settle_delays_protected_samples_without_altering_them() {
        let mut playout = Playout::new(60, 0, 480, true).unwrap();
        let protected =
            std::array::from_fn::<_, 480, _>(|i| if i % 2 == 0 { 0.875 } else { -0.875 });
        let mut output = Vec::new();
        for block in 0..200 {
            let mut pcm = if block == 20 { protected } else { [0.125; 480] };
            let rendered =
                playout.render(&mut pcm, true, true, true, block == 20, Subaudible::NONE);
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
        let mut playout = Playout::new(750, 0, block, true).unwrap();
        for _ in 0..75 {
            let mut pcm = [0.25; 480];
            assert_eq!(
                playout
                    .render(&mut pcm, true, true, true, false, Subaudible::NONE)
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
                    .render(&mut pcm, true, true, true, false, Subaudible::NONE)
                    .mute_prefix,
                0
            );
            assert!(pcm.iter().all(|value| value.abs() <= 0.25));
        }
        assert!(playout.queued.is_empty());
    }
}
