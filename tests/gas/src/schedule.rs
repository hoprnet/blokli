//! Base fee schedule: the levels to visit and the per-block step, bounded by the 12.5% protocol limit.

/// Phase of the scenario a block belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// First block: the base fee is reset to the floor, the only step not bounded by the protocol limit.
    Reset,
    /// Waiting at the floor, with no probes, for the fee history of blokli to hold nothing but this run.
    Warmup,
    /// Climbing towards the target of the current segment.
    Up,
    /// Holding the target of the current segment.
    Hold,
    /// Falling towards the target of the current segment.
    Down,
}

impl Phase {
    /// Name used in the output file.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Reset => "reset",
            Phase::Warmup => "warmup",
            Phase::Up => "up",
            Phase::Hold => "hold",
            Phase::Down => "down",
        }
    }
}

/// A target base fee and the number of blocks to hold it once reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    /// Target base fee in wei
    pub target: u64,
    /// Blocks to hold the target before moving on
    pub hold_blocks: u64,
}

/// The decision for the block that follows an observed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// Base fee to set for the next block, in wei
    pub next_base_fee: u64,
    /// Target of the current segment, in wei
    pub target: u64,
    /// Phase the observed block belongs to
    pub phase: Phase,
    /// Index of the current segment
    pub segment: usize,
}

/// Highest base fee the protocol allows after a block with base fee `parent`.
pub fn max_next_base_fee(parent: u64) -> u64 {
    parent.saturating_add((parent / 8).max(1))
}

/// Lowest base fee the protocol allows after a block with base fee `parent`.
pub fn min_next_base_fee(parent: u64) -> u64 {
    parent - parent / 8
}

/// Move from `parent` towards `target` by at most the protocol limit.
#[cfg(test)]
fn next_base_fee(parent: u64, target: u64) -> u64 {
    next_base_fee_at(parent, target, 100)
}

/// Move from `parent` towards `target` by at most `speed_percent` percent of the protocol limit.
pub fn next_base_fee_at(parent: u64, target: u64, speed_percent: u64) -> u64 {
    let limit = parent / 8;
    let step = (limit.saturating_mul(speed_percent.min(100)) / 100).max(1);
    if target > parent {
        target.min(parent.saturating_add(step))
    } else {
        target.max(parent - step.min(limit))
    }
}

/// Correlated multiplicative noise on the base fee, bounded by the protocol limit.
///
/// The scenario follows a clean trajectory. The base fee actually set is that trajectory times `1 + e`, where `e`
/// is a first-order autoregressive process with a standard deviation of about the requested percentage, so the base
/// fee wanders around the trajectory the way a real one does. Everything is integer arithmetic on a seeded generator,
/// so a run can be reproduced.
#[derive(Debug)]
pub struct Noise {
    state: u64,
    /// Half-width of the innovation, in parts per million
    amplitude_ppm: i64,
    /// Current deviation from the clean trajectory, in parts per million
    deviation_ppm: i64,
}

/// Persistence of the deviation from one block to the next, in percent.
const PERSISTENCE_PERCENT: i64 = 60;
/// Largest deviation from the clean trajectory, in parts per million (50%).
const MAX_DEVIATION_PPM: i64 = 500_000;

impl Noise {
    /// Create noise with a standard deviation of about `percent` percent, from `seed`.
    pub fn new(seed: u64, percent: u64) -> Self {
        // The sum of four uniform draws in [-a, a] has a standard deviation of about 1.15 a, and the autoregression
        // widens it by 1 / sqrt(1 - 0.6^2) = 1.25, so a = percent / 1.44 (in parts per million, percent x 6944).
        let amplitude_ppm = i64::try_from(percent.saturating_mul(6_944)).unwrap_or(i64::MAX / 8);
        Self {
            state: seed.max(1),
            amplitude_ppm,
            deviation_ppm: 0,
        }
    }

    /// xorshift64*
    fn next_u64(&mut self) -> u64 {
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn draw(&mut self) -> i64 {
        if self.amplitude_ppm == 0 {
            return 0;
        }
        let span = u64::try_from(2 * self.amplitude_ppm + 1).unwrap_or(1);
        let uniform = i64::try_from(self.next_u64() % span).unwrap_or(0);
        uniform - self.amplitude_ppm
    }

    /// The base fee for the block after one with base fee `parent`, given the clean trajectory's next value.
    ///
    /// When `calm` the noise is a quarter as strong, so the base fee settles near the trajectory.
    pub fn apply(&mut self, parent: u64, clean_next: u64, calm: bool) -> u64 {
        let mut innovation: i64 = (0..4).map(|_| self.draw()).sum::<i64>();
        if calm {
            innovation /= 4;
        }
        self.deviation_ppm =
            (self.deviation_ppm * PERSISTENCE_PERCENT / 100 + innovation).clamp(-MAX_DEVIATION_PPM, MAX_DEVIATION_PPM);
        let factor = u128::try_from(1_000_000 + self.deviation_ppm).unwrap_or(1_000_000);
        let noisy = u64::try_from(u128::from(clean_next) * factor / 1_000_000).unwrap_or(clean_next);
        noisy.clamp(min_next_base_fee(parent), max_next_base_fee(parent)).max(1)
    }
}

/// Pauses of a ramp: now and then the clean ramp stops for a few blocks, as the base fee does when demand is flat.
#[derive(Debug)]
pub struct Stalls {
    state: u64,
    /// Chance, in percent, that a ramp block starts a pause
    percent: u64,
    /// Blocks left in the current pause
    remaining: u64,
    /// Whether the block after a pause is still to come, which never starts a pause
    cooling: bool,
}

/// Longest pause, in blocks. A pause is between 2 and this many blocks.
const MAX_STALL_BLOCKS: u64 = 6;

impl Stalls {
    /// Create pauses that start with `percent` percent chance on a ramp block, from `seed`.
    pub fn new(seed: u64, percent: u64) -> Self {
        Self {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).max(1),
            percent,
            remaining: 0,
            cooling: false,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Whether the ramp pauses on this block. Call it once per ramp block.
    pub fn pause(&mut self) -> bool {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.cooling = self.remaining == 0;
            return true;
        }
        if self.cooling {
            self.cooling = false;
            return false;
        }
        if self.percent > 0 && self.next_u64() % 100 < self.percent {
            self.remaining = self.next_u64() % (MAX_STALL_BLOCKS - 1) + 1;
            return true;
        }
        false
    }
}

/// Segments of the scenario: up through every level, then back down.
///
/// The way up holds each level for `hold_up` blocks. The way down passes through the levels below the top one, holds
/// each for `hold_down` blocks (zero by default, so the fall is continuous), and ends at the floor.
pub fn build_segments(levels: &[u64], floor: u64, hold_up: u64, hold_down: u64, tail: u64) -> Vec<Segment> {
    let mut segments: Vec<Segment> = levels
        .iter()
        .map(|&target| Segment {
            target,
            hold_blocks: hold_up,
        })
        .collect();
    segments.extend(levels.iter().rev().skip(1).map(|&target| Segment {
        target,
        hold_blocks: hold_down,
    }));
    segments.push(Segment {
        target: floor,
        hold_blocks: tail,
    });
    segments
}

/// Walks through the segments, one observed block at a time.
#[derive(Debug)]
pub struct Scenario {
    segments: Vec<Segment>,
    speed_percent: u64,
    index: usize,
    held: u64,
}

impl Scenario {
    /// Create a scenario over `segments`, moving at `speed_percent` percent of the protocol limit between levels.
    pub fn new(segments: Vec<Segment>, speed_percent: u64) -> Self {
        Self {
            segments,
            speed_percent,
            index: 0,
            held: 0,
        }
    }

    /// Decide the base fee of the block after one observed with `observed` base fee.
    ///
    /// Call it once per block. Returns `None` once the last segment has been reached.
    pub fn step(&mut self, observed: u64) -> Option<Step> {
        loop {
            let segment = *self.segments.get(self.index)?;
            if observed == segment.target {
                if self.held >= segment.hold_blocks {
                    self.index += 1;
                    self.held = 0;
                    continue;
                }
                self.held += 1;
                return Some(Step {
                    next_base_fee: segment.target,
                    target: segment.target,
                    phase: Phase::Hold,
                    segment: self.index,
                });
            }
            let phase = if segment.target > observed {
                Phase::Up
            } else {
                Phase::Down
            };
            return Some(Step {
                next_base_fee: next_base_fee_at(observed, segment.target, self.speed_percent),
                target: segment.target,
                phase,
                segment: self.index,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_is_bounded_by_the_protocol_limit() {
        assert_eq!(next_base_fee(800, 10_000), 900);
        assert_eq!(next_base_fee(800, 850), 850);
        assert_eq!(next_base_fee(800, 100), 700);
        assert_eq!(next_base_fee(800, 790), 790);
    }

    #[test]
    fn step_moves_at_least_one_wei_up_at_tiny_values() {
        assert_eq!(next_base_fee(5, 100), 6);
        assert_eq!(next_base_fee(20, 100), 22);
    }

    #[test]
    fn step_never_leaves_the_protocol_bounds() {
        let mut fee: u64 = 20;
        for _ in 0..500 {
            let next = next_base_fee(fee, 20_000_000_000);
            assert!(next <= max_next_base_fee(fee));
            assert!(next >= min_next_base_fee(fee));
            fee = next;
        }
        assert_eq!(fee, 20_000_000_000);
    }

    #[test]
    fn no_noise_leaves_the_trajectory_alone() {
        let mut noise = Noise::new(1, 0);
        assert_eq!(noise.apply(1_000, 1_100, false), 1_100);
        assert_eq!(noise.apply(1_100, 1_200, true), 1_200);
    }

    #[test]
    fn noise_never_leaves_the_protocol_bounds_and_is_reproducible() {
        let run = |seed: u64| -> Vec<u64> {
            let mut noise = Noise::new(seed, 10);
            let mut parent: u64 = 10_000_000;
            let mut fees = Vec::new();
            for _ in 0..2_000 {
                let next = noise.apply(parent, max_next_base_fee(parent), false);
                assert!(next <= max_next_base_fee(parent));
                assert!(next >= min_next_base_fee(parent));
                fees.push(next);
                parent = next.clamp(1_000_000, 1_000_000_000);
            }
            fees
        };
        assert_eq!(run(7), run(7));
        assert_ne!(run(7), run(8));
    }

    #[test]
    fn noise_wanders_around_the_trajectory() {
        let mut noise = Noise::new(3, 10);
        let ratios: Vec<f64> = (0..5_000)
            .map(|_| noise.apply(1_000_000, 1_000_000, false) as f64 / 1_000_000.0)
            .collect();
        let mean = ratios.iter().sum::<f64>() / ratios.len() as f64;
        let spread = ratios.iter().map(|r| (r - mean).abs()).fold(0.0, f64::max);
        assert!((mean - 1.0).abs() < 0.03, "mean {mean}");
        assert!(spread > 0.1, "spread {spread}");
    }

    #[test]
    fn noise_has_the_requested_standard_deviation() {
        for percent in [3, 12] {
            let mut noise = Noise::new(3, percent);
            // The deviation itself, as the protocol limit would clip the base fee at 12.5%.
            let deviations: Vec<f64> = (0..20_000)
                .map(|_| {
                    noise.apply(1_000_000, 1_000_000, false);
                    noise.deviation_ppm as f64 / 10_000.0
                })
                .collect();
            let mean = deviations.iter().sum::<f64>() / deviations.len() as f64;
            let variance = deviations.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / deviations.len() as f64;
            let measured = variance.sqrt();
            assert!(
                (measured / percent as f64 - 1.0).abs() < 0.05,
                "requested {percent}%, measured {measured}%"
            );
        }
    }

    #[test]
    fn calm_noise_stays_closer_to_the_trajectory() {
        let spread = |calm: bool| -> f64 {
            let mut noise = Noise::new(5, 12);
            (0..3_000)
                .map(|_| (noise.apply(1_000_000, 1_000_000, calm) as f64 / 1_000_000.0 - 1.0).abs())
                .sum::<f64>()
        };
        assert!(spread(true) < spread(false) / 2.0);
    }

    #[test]
    fn pauses_last_between_two_and_six_blocks() {
        let mut stalls = Stalls::new(9, 10);
        let mut runs: Vec<u64> = Vec::new();
        let mut current: u64 = 0;
        for _ in 0..5_000 {
            if stalls.pause() {
                current += 1;
            } else if current > 0 {
                runs.push(current);
                current = 0;
            }
        }
        assert!(runs.len() > 20);
        assert!(runs.iter().all(|&run| (2..=MAX_STALL_BLOCKS).contains(&run)));
    }

    #[test]
    fn no_pauses_without_a_chance() {
        let mut stalls = Stalls::new(9, 0);
        assert!((0..1_000).all(|_| !stalls.pause()));
    }

    #[test]
    fn segments_go_up_through_the_levels_and_back_to_the_floor() {
        let segments = build_segments(&[10, 20, 30], 1, 5, 0, 0);
        let targets: Vec<u64> = segments.iter().map(|s| s.target).collect();
        let holds: Vec<u64> = segments.iter().map(|s| s.hold_blocks).collect();
        assert_eq!(targets, vec![10, 20, 30, 20, 10, 1]);
        assert_eq!(holds, vec![5, 5, 5, 0, 0, 0]);
    }

    #[test]
    fn the_tail_is_held_at_the_floor() {
        let mut scenario = Scenario::new(build_segments(&[16, 32], 8, 3, 0, 4), 100);
        let mut observed: u64 = 8;
        let mut at_floor = 0;
        while let Some(step) = scenario.step(observed) {
            if step.phase == Phase::Hold && step.target == 8 {
                at_floor += 1;
            }
            observed = step.next_base_fee;
        }
        assert_eq!(at_floor, 4);
    }

    #[test]
    fn scenario_holds_each_level_for_the_requested_blocks() {
        let mut scenario = Scenario::new(build_segments(&[16, 32], 8, 3, 0, 0), 100);
        let mut observed: u64 = 8;
        let mut trace: Vec<(Phase, u64)> = Vec::new();
        while let Some(step) = scenario.step(observed) {
            trace.push((step.phase, step.target));
            observed = step.next_base_fee;
        }
        let holds_at = |target: u64| trace.iter().filter(|&&(p, t)| p == Phase::Hold && t == target).count();
        assert_eq!(holds_at(16), 3);
        assert_eq!(holds_at(32), 3);
        assert_eq!(holds_at(8), 0);
        assert_eq!(observed, 8);
    }
}
