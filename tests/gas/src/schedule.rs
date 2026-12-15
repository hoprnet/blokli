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
pub fn next_base_fee(parent: u64, target: u64) -> u64 {
    if target > parent {
        target.min(max_next_base_fee(parent))
    } else {
        target.max(min_next_base_fee(parent))
    }
}

/// Segments of the scenario: up through every level, then back down.
///
/// The way up holds each level for `hold_up` blocks. The way down passes through the levels below the top one, holds
/// each for `hold_down` blocks (zero by default, so the fall is continuous), and ends at the floor.
pub fn build_segments(levels: &[u64], floor: u64, hold_up: u64, hold_down: u64) -> Vec<Segment> {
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
        hold_blocks: 0,
    });
    segments
}

/// Walks through the segments, one observed block at a time.
#[derive(Debug)]
pub struct Scenario {
    segments: Vec<Segment>,
    index: usize,
    held: u64,
}

impl Scenario {
    /// Create a scenario over `segments`.
    pub fn new(segments: Vec<Segment>) -> Self {
        Self {
            segments,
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
                next_base_fee: next_base_fee(observed, segment.target),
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
    fn segments_go_up_through_the_levels_and_back_to_the_floor() {
        let segments = build_segments(&[10, 20, 30], 1, 5, 0);
        let targets: Vec<u64> = segments.iter().map(|s| s.target).collect();
        let holds: Vec<u64> = segments.iter().map(|s| s.hold_blocks).collect();
        assert_eq!(targets, vec![10, 20, 30, 20, 10, 1]);
        assert_eq!(holds, vec![5, 5, 5, 0, 0, 0]);
    }

    #[test]
    fn scenario_holds_each_level_for_the_requested_blocks() {
        let mut scenario = Scenario::new(build_segments(&[16, 32], 8, 3, 0));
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
