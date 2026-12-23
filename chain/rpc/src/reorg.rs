//! Chain reorganization detection from block headers.
//!
//! `eth_getLogs` never returns logs with `removed: true`. Thus a reorganization shows only in the
//! parent hashes of the block headers. The detector keeps a window of recent headers and compares
//! the parent hash of each new head with the stored hash of the block below it. If they differ, it
//! walks back over stored and fetched headers to the common ancestor.
//!
//! The detector observes only. It changes neither the published chain tip nor the indexed data.
//! Recovery is driven by post-finality verification. The detector runs in its own task, which the
//! tracker feeds through a `watch` channel. A tip refresh never waits for a header fetch, and a
//! failed or hung fetch never fails a refresh. The fetches share the RPC rate limiter with the tip
//! reads, so a burst of fetches can still slow a later tip read.
//!
//! A failed check is not retried on a timer. The detector retries with the next new head. The
//! counter counts observed switches between chains, so an endpoint that alternates between two forks
//! raises it repeatedly.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use hopr_bindings::exports::alloy::primitives::B256;
#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::telemetry::{SimpleCounter, SimpleHistogram};
use tokio::sync::watch;
#[cfg(all(feature = "telemetry", not(test)))]
use tracing::error;
use tracing::{debug, warn};

use crate::{
    errors::{Result, RpcError},
    tip::{BlockHeaderInfo, TipSource},
};

/// Number of recent headers that the detector keeps.
///
/// This is larger than the depth at which post-finality verification stops caring on the supported
/// chains, and small enough that the fetch for a gap or a walk-back is one cheap batch. A reorganization
/// that replaces more blocks than this has an unknown depth.
pub(crate) const REORG_WINDOW: u64 = 64;

/// Longest time that one check, including all its header fetches, may take.
///
/// Expiry counts as a failed fetch. Without a limit, one hung response would stop the detection
/// until the next restart.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Number of headers that one walk-back request fetches.
const WALK_BACK_CHUNK: u64 = 8;

/// A block that is known by its number and hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockRef {
    pub number: u64,
    pub hash: B256,
}

impl From<BlockHeaderInfo> for BlockRef {
    fn from(header: BlockHeaderInfo) -> Self {
        Self {
            number: header.number,
            hash: header.hash,
        }
    }
}

/// A reorganization that the detector found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReorgEvent {
    /// Newest block that both chains share. `None` if it lies below the window.
    pub ancestor: Option<BlockRef>,
    /// Number of headers in the window before the reorganization.
    pub window_len: usize,
    /// Number of stored blocks that the new chain replaced. `None` if the window was exceeded.
    pub depth: Option<u64>,
    /// Head that the detector stored before.
    pub old_head: BlockHeaderInfo,
    /// Head that revealed the reorganization.
    pub new_head: BlockHeaderInfo,
}

/// Result of one observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReorgOutcome {
    /// First observation, only seeds the window.
    Seeded,
    /// The head is a known block, for example from a lagging backend. The window is unchanged.
    Unchanged,
    /// The new blocks extend the stored chain.
    Extended,
    /// The gap to the stored head exceeds the window. The window restarted at the new head.
    GapReset,
    /// The new head belongs to another chain than the stored head.
    Reorg(Box<ReorgEvent>),
}

/// Window of recent headers with the logic that finds the common ancestor.
#[derive(Debug, Default)]
pub(crate) struct ReorgDetector {
    /// Contiguous, ascending and linked by parent hashes.
    window: VecDeque<BlockHeaderInfo>,
}

fn not_linked(detail: &str) -> RpcError {
    RpcError::Other(format!("fetched block headers do not link: {detail}"))
}

/// Checks that `headers` are the blocks `from..=to` in order, and that each links to the previous one.
fn check_range(headers: &[BlockHeaderInfo], from: u64, to: u64) -> Result<()> {
    if from > to || headers.len() as u64 != (to - from).saturating_add(1) {
        return Err(not_linked("unexpected number of headers"));
    }
    for (offset, header) in headers.iter().enumerate() {
        if from.checked_add(offset as u64) != Some(header.number) {
            return Err(not_linked("unexpected block number"));
        }
        if offset > 0 && header.parent_hash != headers[offset - 1].hash {
            return Err(not_linked("parent hash mismatch"));
        }
    }
    Ok(())
}

impl ReorgDetector {
    fn stored(&self, number: u64) -> Option<BlockHeaderInfo> {
        let first = self.window.front()?.number;
        let index = usize::try_from(number.checked_sub(first)?).ok()?;
        self.window.get(index).copied()
    }

    fn trim(&mut self) {
        while self.window.len() as u64 > REORG_WINDOW {
            self.window.pop_front();
        }
    }

    fn reset_to(&mut self, chain: impl IntoIterator<Item = BlockHeaderInfo>) {
        self.window.clear();
        self.window.extend(chain);
        self.trim();
    }

    /// Compares a new head with the window and updates the window.
    ///
    /// If a fetch fails or the fetched headers do not link, the function returns an error and leaves
    /// the window unchanged. The caller retries with the next observation.
    pub(crate) async fn observe(&mut self, head: BlockHeaderInfo, source: &dyn TipSource) -> Result<ReorgOutcome> {
        let Some(stored_head) = self.window.back().copied() else {
            self.window.push_back(head);
            return Ok(ReorgOutcome::Seeded);
        };

        // A head below the window cannot be compared. A backend that lags behind produces it, so it is
        // never counted and leaves the window unchanged. A real reorganization shows once the new
        // chain reaches the heights of the window.
        if self.window.front().is_some_and(|front| head.number < front.number) {
            return Ok(ReorgOutcome::Unchanged);
        }
        if self.stored(head.number).is_some_and(|known| known.hash == head.hash) {
            return Ok(ReorgOutcome::Unchanged);
        }

        // Ascending chain of new headers that ends at the head.
        let mut new_chain = vec![head];
        let missing = head.number.saturating_sub(stored_head.number).saturating_sub(1);
        if missing > 0 {
            let (from, to) = (stored_head.number.saturating_add(1), head.number.saturating_sub(1));
            if missing > REORG_WINDOW {
                debug!(
                    stored = stored_head.number,
                    head = head.number,
                    "block gap exceeds the reorganization window, restarting the window"
                );
                self.reset_to([head]);
                return Ok(ReorgOutcome::GapReset);
            }

            let mut fetched = source.block_headers(from, to).await?;
            check_range(&fetched, from, to)?;
            if fetched.last().is_some_and(|last| last.hash != head.parent_hash) {
                return Err(not_linked("gap does not link to the new head"));
            }
            fetched.push(head);
            new_chain = fetched;
        }

        let first = new_chain[0];
        if stored_head.number.checked_add(1) == Some(first.number) && first.parent_hash == stored_head.hash {
            self.window.extend(new_chain);
            self.trim();
            return Ok(ReorgOutcome::Extended);
        }

        let window_len = self.window.len();
        let ancestor = self.walk_back(&mut new_chain, source).await?;
        let event = ReorgEvent {
            ancestor,
            window_len,
            depth: ancestor.map(|ancestor| stored_head.number.saturating_sub(ancestor.number)),
            old_head: stored_head,
            new_head: head,
        };

        match ancestor {
            Some(ancestor) => {
                while self.window.back().is_some_and(|stored| stored.number > ancestor.number) {
                    self.window.pop_back();
                }
                self.window.extend(new_chain);
                self.trim();
            }
            None => self.reset_to(new_chain),
        }
        Ok(ReorgOutcome::Reorg(Box::new(event)))
    }

    /// Prepends fetched headers to `new_chain` until its first header links to a stored block.
    ///
    /// Returns the shared block, or `None` if the chain goes below the window. The block below the
    /// first stored header counts too: its hash is the stored parent hash of that header.
    async fn walk_back(
        &self,
        new_chain: &mut Vec<BlockHeaderInfo>,
        source: &dyn TipSource,
    ) -> Result<Option<BlockRef>> {
        let mut prepend: Vec<BlockHeaderInfo> = Vec::new();
        let mut cache: Vec<BlockHeaderInfo> = Vec::new();
        let mut current = new_chain[0];
        let front = self.window.front().copied();
        let window_start = front.map_or(0, |stored| stored.number);

        let ancestor = loop {
            let Some(below) = current.number.checked_sub(1) else {
                break None;
            };
            let Some(stored) = self.stored(below) else {
                break front
                    .filter(|front| front.number == current.number && front.parent_hash == current.parent_hash)
                    .map(|front| BlockRef {
                        number: below,
                        hash: front.parent_hash,
                    });
            };
            if stored.hash == current.parent_hash {
                break Some(stored.into());
            }

            let parent = match cache.iter().find(|header| header.number == below) {
                Some(parent) => *parent,
                None => {
                    let from = window_start.max(below.saturating_sub(WALK_BACK_CHUNK - 1));
                    let fetched = source.block_headers(from, below).await?;
                    check_range(&fetched, from, below)?;
                    cache = fetched;
                    cache
                        .last()
                        .copied()
                        .ok_or_else(|| not_linked("empty walk-back response"))?
                }
            };
            if parent.hash != current.parent_hash {
                return Err(not_linked("walk-back header is not the parent"));
            }
            prepend.push(parent);
            current = parent;
        };

        prepend.reverse();
        new_chain.splice(0..0, prepend);
        Ok(ancestor)
    }
}

fn short(hash: B256) -> String {
    format!("{hash:#x}")
}

fn report(event: &ReorgEvent) {
    match (event.ancestor, event.depth) {
        (Some(ancestor), Some(depth)) => warn!(
            window = event.window_len,
            depth,
            ancestor_number = ancestor.number,
            ancestor_hash = %short(ancestor.hash),
            old_head_number = event.old_head.number,
            old_head_hash = %short(event.old_head.hash),
            new_head_number = event.new_head.number,
            new_head_hash = %short(event.new_head.hash),
            "chain reorganization detected"
        ),
        _ => warn!(
            window = event.window_len,
            old_head_number = event.old_head.number,
            old_head_hash = %short(event.old_head.hash),
            new_head_number = event.new_head.number,
            new_head_hash = %short(event.new_head.hash),
            "chain reorganization detected, depth unknown, window exceeded"
        ),
    }
    record_reorg_metrics(event.depth);
}

/// Consumes observed heads until the sender of the channel is dropped.
///
/// `on_reorg` is called for each detected reorganization.
async fn drive(
    source: Arc<dyn TipSource>,
    mut heads: watch::Receiver<Option<BlockHeaderInfo>>,
    mut on_reorg: impl FnMut(&ReorgEvent) + Send,
) {
    let mut detector = ReorgDetector::default();
    let mut failing = false;

    loop {
        let head = *heads.borrow_and_update();
        if let Some(head) = head {
            let checked = match tokio::time::timeout(CHECK_TIMEOUT, detector.observe(head, source.as_ref())).await {
                Ok(result) => result,
                Err(_) => Err(RpcError::Other("block header fetch timed out".to_string())),
            };
            match checked {
                Ok(outcome) => {
                    if failing {
                        if outcome == ReorgOutcome::GapReset {
                            warn!(
                                head = head.number,
                                "block gap exceeded the window after failed checks, a reorganization may have been \
                                 missed"
                            );
                        } else {
                            debug!("block header fetches for reorganization detection succeeded again");
                        }
                        failing = false;
                    }
                    if let ReorgOutcome::Reorg(event) = outcome {
                        on_reorg(&event);
                    }
                }
                Err(error) => {
                    if failing {
                        debug!(%error, "failed to check the chain for a reorganization, retrying with the next head");
                    } else {
                        warn!(%error, "failed to check the chain for a reorganization, retrying with the next head");
                    }
                    failing = true;
                }
            }
        }

        if heads.changed().await.is_err() {
            return;
        }
    }
}

/// Background task of the tracker that detects reorganizations from the observed heads.
pub(crate) async fn run_reorg_detector(source: Arc<dyn TipSource>, heads: watch::Receiver<Option<BlockHeaderInfo>>) {
    drive(source, heads, report).await;
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_CHAIN_REORGS_TOTAL: Option<SimpleCounter> =
        SimpleCounter::new(
            "blokli_chain_reorgs_total",
            "Chain reorganizations detected from block headers, including those deeper than the window",
        ).inspect_err(|error| error!(%error, metric = "blokli_chain_reorgs_total", "failed to register telemetry metric")).ok();
    static ref METRIC_CHAIN_REORG_DEPTH_BLOCKS: Option<SimpleHistogram> =
        SimpleHistogram::new(
            "blokli_chain_reorg_depth_blocks",
            "Number of stored blocks that a detected reorganization replaced",
            vec![1.0, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 16.0, 32.0, 64.0],
        ).inspect_err(|error| error!(%error, metric = "blokli_chain_reorg_depth_blocks", "failed to register telemetry metric")).ok();
}

fn record_reorg_metrics(depth: Option<u64>) {
    #[cfg(all(feature = "telemetry", not(test)))]
    {
        if let Some(metric) = METRIC_CHAIN_REORGS_TOTAL.as_ref() {
            metric.increment();
        }
        if let (Some(metric), Some(depth)) = (METRIC_CHAIN_REORG_DEPTH_BLOCKS.as_ref(), depth) {
            metric.observe(depth as f64);
        }
    }

    #[cfg(not(all(feature = "telemetry", not(test))))]
    let _ = depth;
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use blokli_chain_types::utils::create_anvil;
    use hopr_bindings::exports::alloy::{
        primitives::B256,
        rpc::client::ClientBuilder,
        transports::{http::ReqwestTransport, layers::RetryBackoffLayer},
    };
    use tokio::{sync::watch, time::sleep};

    use super::{BlockRef, REORG_WINDOW, ReorgDetector, ReorgEvent, ReorgOutcome, drive};
    use crate::{
        errors::{Result, RpcError},
        rpc::{RpcOperations, RpcOperationsConfig},
        tip::{BlockHeaderInfo, RpcTipSource, TipObservation, TipSource},
    };

    fn hash(number: u64, fork: u8) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[0] = fork;
        bytes[24..].copy_from_slice(&number.to_be_bytes());
        B256::from(bytes)
    }

    /// Header of `number` on fork `fork`. Blocks below `fork_from` belong to the canonical fork 0.
    fn header(number: u64, fork: u8, fork_from: u64) -> BlockHeaderInfo {
        let fork_of = |n: u64| if n >= fork_from { fork } else { 0 };
        BlockHeaderInfo {
            number,
            hash: hash(number, fork_of(number)),
            parent_hash: hash(number.wrapping_sub(1), fork_of(number.wrapping_sub(1))),
        }
    }

    fn anc(number: u64) -> BlockRef {
        main(number).into()
    }

    fn main(number: u64) -> BlockHeaderInfo {
        header(number, 0, 0)
    }

    fn forked(number: u64, fork_from: u64) -> BlockHeaderInfo {
        header(number, 1, fork_from)
    }

    #[derive(Default)]
    struct MockSource {
        chain: Mutex<BTreeMap<u64, BlockHeaderInfo>>,
        fail: AtomicBool,
        fetches: Mutex<Vec<(u64, u64)>>,
    }

    impl MockSource {
        fn set(&self, headers: impl IntoIterator<Item = BlockHeaderInfo>) {
            let mut chain = self.chain.lock().unwrap();
            chain.clear();
            chain.extend(headers.into_iter().map(|header| (header.number, header)));
        }

        fn fetches(&self) -> Vec<(u64, u64)> {
            self.fetches.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TipSource for MockSource {
        async fn observe(&self) -> Result<TipObservation> {
            Err(RpcError::Other("unused".to_string()))
        }

        async fn block_headers(&self, from: u64, to: u64) -> Result<Vec<BlockHeaderInfo>> {
            self.fetches.lock().unwrap().push((from, to));
            if self.fail.load(Ordering::SeqCst) {
                return Err(RpcError::Other("fetch failed".to_string()));
            }
            let chain = self.chain.lock().unwrap();
            (from..=to)
                .map(|number| {
                    chain
                        .get(&number)
                        .copied()
                        .ok_or_else(|| RpcError::Other(format!("block {number} is not available")))
                })
                .collect()
        }
    }

    async fn seeded(source: &MockSource, up_to: u64) -> ReorgDetector {
        let mut detector = ReorgDetector::default();
        assert_eq!(
            detector.observe(main(up_to - 3), source).await.unwrap(),
            ReorgOutcome::Seeded
        );
        for number in up_to - 2..=up_to {
            assert_eq!(
                detector.observe(main(number), source).await.unwrap(),
                ReorgOutcome::Extended
            );
        }
        detector
    }

    fn reorg(outcome: ReorgOutcome) -> ReorgEvent {
        match outcome {
            ReorgOutcome::Reorg(event) => *event,
            other => panic!("expected a reorganization, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_depth_one_replacement_at_the_same_height() {
        let source = MockSource::default();
        source.set((90..=100).map(|n| forked(n, 100)));
        let mut detector = seeded(&source, 100).await;

        let event = reorg(detector.observe(forked(100, 100), &source).await.unwrap());
        assert_eq!(
            event,
            ReorgEvent {
                window_len: 4,
                ancestor: Some(anc(99)),
                depth: Some(1),
                old_head: main(100),
                new_head: forked(100, 100),
            }
        );
        // The parent was already stored, so nothing was fetched.
        assert!(source.fetches().is_empty());
        // The window follows the new chain.
        assert_eq!(
            detector.observe(forked(101, 100), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    #[tokio::test]
    async fn test_depth_two_replacement_above_the_head() {
        let source = MockSource::default();
        source.set((90..=101).map(|n| forked(n, 99)));
        let mut detector = seeded(&source, 100).await;

        // The new head 101 does not link to the stored 100. The walk-back fetches 100 and 99.
        let event = reorg(detector.observe(forked(101, 99), &source).await.unwrap());
        assert_eq!(
            event,
            ReorgEvent {
                window_len: 4,
                ancestor: Some(anc(98)),
                depth: Some(2),
                old_head: main(100),
                new_head: forked(101, 99),
            }
        );
        assert_eq!(source.fetches(), vec![(97, 100)]);
    }

    #[tokio::test]
    async fn test_gap_without_mismatch_is_not_a_reorg() {
        let source = MockSource::default();
        source.set((90..=105).map(main));
        let mut detector = seeded(&source, 100).await;

        assert_eq!(
            detector.observe(main(105), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
        assert_eq!(source.fetches(), vec![(101, 104)]);
    }

    #[tokio::test]
    async fn test_several_blocks_between_observations_with_reorg_inside_the_gap() {
        let source = MockSource::default();
        source.set((90..=104).map(|n| forked(n, 99)));
        let mut detector = seeded(&source, 100).await;

        let event = reorg(detector.observe(forked(104, 99), &source).await.unwrap());
        assert_eq!(event.ancestor, Some(anc(98)));
        assert_eq!(event.depth, Some(2));
        assert_eq!(event.old_head, main(100));
        // One request covers the gap. The walk-back then fetches the blocks below the first fetched header.
        assert_eq!(source.fetches(), vec![(101, 103), (97, 100)]);
    }

    #[tokio::test]
    async fn test_lagging_backend_returning_a_known_head_is_ignored() {
        let source = MockSource::default();
        let mut detector = seeded(&source, 100).await;

        assert_eq!(
            detector.observe(main(98), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        assert_eq!(
            detector.observe(main(100), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        assert_eq!(
            detector.observe(main(101), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
        assert!(source.fetches().is_empty());
    }

    #[tokio::test]
    async fn test_fetch_failure_leaves_the_window_unchanged_and_the_retry_succeeds() {
        let source = MockSource::default();
        source.set((90..=105).map(main));
        let mut detector = seeded(&source, 100).await;

        source.fail.store(true, Ordering::SeqCst);
        assert!(detector.observe(main(105), &source).await.is_err());
        source.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            detector.observe(main(105), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    #[tokio::test]
    async fn test_fetched_headers_that_do_not_link_are_rejected() {
        let source = MockSource::default();
        // The gap headers come from another fork than the new head.
        source.set((90..=104).map(|n| forked(n, 101)));
        let mut detector = seeded(&source, 100).await;

        assert!(detector.observe(main(105), &source).await.is_err());
        // The window is unchanged. A consistent backend then yields the normal outcome.
        source.set((90..=105).map(main));
        assert_eq!(
            detector.observe(main(105), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    #[tokio::test]
    async fn test_gap_above_the_window_resets_without_counting() {
        let source = MockSource::default();
        let mut detector = seeded(&source, 100).await;

        let far = 100 + REORG_WINDOW + 2;
        assert_eq!(
            detector.observe(main(far), &source).await.unwrap(),
            ReorgOutcome::GapReset
        );
        assert!(source.fetches().is_empty());
        assert_eq!(
            detector.observe(main(far + 1), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    #[tokio::test]
    async fn test_reorg_deeper_than_the_window_has_unknown_depth() {
        let source = MockSource::default();
        // Fill the whole window on the old chain, then switch to a fork from block 1.
        source.set((0..=300).map(|n| forked(n, 1)));
        let mut detector = ReorgDetector::default();
        for number in 200..=200 + REORG_WINDOW + 10 {
            detector.observe(main(number), &source).await.unwrap();
        }
        let old_head = main(200 + REORG_WINDOW + 10);

        let event = reorg(detector.observe(forked(old_head.number, 1), &source).await.unwrap());
        assert_eq!(event.ancestor, None);
        assert_eq!(event.depth, None);
        assert_eq!(event.old_head, old_head);
        // The window restarted on the new chain.
        assert_eq!(
            detector.observe(forked(old_head.number + 1, 1), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    /// Asserts that the window is contiguous, linked by parent hashes and within the limit.
    fn assert_window_valid(detector: &ReorgDetector) {
        assert!(detector.window.len() as u64 <= REORG_WINDOW);
        for (index, header) in detector.window.iter().enumerate().skip(1) {
            let previous = detector.window[index - 1];
            assert_eq!(header.number, previous.number + 1);
            assert_eq!(header.parent_hash, previous.hash);
        }
    }

    #[tokio::test]
    async fn test_head_below_the_stored_head_on_another_fork_walks_back_to_the_ancestor() {
        let source = MockSource::default();
        source.set((90..=100).map(|n| forked(n, 98)));
        let mut detector = seeded(&source, 100).await;

        // The new head 99 is lower than the stored head 100 and its parent 98 is on the other fork.
        let event = reorg(detector.observe(forked(99, 98), &source).await.unwrap());
        assert_eq!(
            event,
            ReorgEvent {
                window_len: 4,
                ancestor: Some(anc(97)),
                depth: Some(3),
                old_head: main(100),
                new_head: forked(99, 98),
            }
        );
        assert_eq!(source.fetches(), vec![(97, 98)]);
        // The window now ends at the new, lower head and follows the new chain.
        assert_eq!(detector.window.back().copied(), Some(forked(99, 98)));
        assert_window_valid(&detector);
        assert_eq!(
            detector.observe(forked(100, 98), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    #[tokio::test]
    async fn test_head_below_the_stored_head_with_an_unlinked_parent_is_a_reorg_without_fetch() {
        let source = MockSource::default();
        let mut detector = seeded(&source, 100).await;

        // Block 98 on another fork, its parent 97 is stored.
        let event = reorg(detector.observe(forked(98, 98), &source).await.unwrap());
        assert_eq!(event.ancestor, Some(anc(97)));
        assert_eq!(event.depth, Some(3));
        assert!(source.fetches().is_empty());
        assert_window_valid(&detector);
    }

    #[tokio::test]
    async fn test_repeated_reorgs_in_a_row_are_each_detected() {
        let source = MockSource::default();
        let mut detector = seeded(&source, 100).await;

        // main -> fork 1 at height 100, depth 1.
        let event = reorg(detector.observe(forked(100, 100), &source).await.unwrap());
        assert_eq!((event.ancestor, event.depth), (Some(anc(99)), Some(1)));
        assert_window_valid(&detector);

        // Back to the original block 100, depth 1 again.
        let event = reorg(detector.observe(main(100), &source).await.unwrap());
        assert_eq!((event.ancestor, event.depth), (Some(anc(99)), Some(1)));
        assert_eq!(event.old_head, forked(100, 100));
        assert_window_valid(&detector);

        // Another fork replaces blocks 99 and 100 and extends to 101, fetching what it needs.
        source.set((90..=101).map(|n| header(n, 2, 99)));
        let event = reorg(detector.observe(header(101, 2, 99), &source).await.unwrap());
        assert_eq!(event.ancestor, Some(anc(98)));
        assert_eq!(event.depth, Some(2));
        assert_eq!(event.old_head, main(100));
        assert_window_valid(&detector);

        // The same head again is not a new reorg, and a following block extends.
        assert_eq!(
            detector.observe(header(101, 2, 99), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        assert_eq!(
            detector.observe(header(102, 2, 99), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
    }

    #[tokio::test]
    async fn test_reorg_as_deep_as_the_window_allows_is_measured() {
        let source = MockSource::default();
        // The window holds 187..=250 and the fork starts at 220, so 31 stored blocks are replaced.
        source.set((100..=251).map(|n| forked(n, 220)));
        let mut detector = ReorgDetector::default();
        for number in 187..=250 {
            detector.observe(main(number), &source).await.unwrap();
        }
        assert_eq!(detector.window.len() as u64, REORG_WINDOW);

        let event = reorg(detector.observe(forked(251, 220), &source).await.unwrap());
        assert_eq!(event.ancestor, Some(anc(219)));
        assert_eq!(event.depth, Some(31));
        assert_window_valid(&detector);
    }

    #[tokio::test]
    async fn test_window_never_exceeds_its_limit() {
        let source = MockSource::default();
        source.set((0..=700).map(|n| forked(n, 450)));
        let mut detector = ReorgDetector::default();

        // Plain extension far beyond the limit.
        for number in 0..400 {
            detector.observe(main(number), &source).await.unwrap();
            assert_window_valid(&detector);
        }
        assert_eq!(detector.window.len() as u64, REORG_WINDOW);

        // A gap that fits the window.
        detector.observe(main(440), &source).await.unwrap();
        assert_window_valid(&detector);

        // A reorg that refills the window, and a gap above the window.
        source.set((0..=700).map(|n| forked(n, 380)));
        detector.observe(forked(401, 380), &source).await.unwrap();
        assert_window_valid(&detector);
        assert_eq!(
            detector.observe(forked(600, 380), &source).await.unwrap(),
            ReorgOutcome::GapReset
        );
        assert_window_valid(&detector);
        for number in 601..=700 {
            detector.observe(forked(number, 380), &source).await.unwrap();
            assert_window_valid(&detector);
        }
        assert_eq!(detector.window.len() as u64, REORG_WINDOW);
    }

    /// Causes a real reorganization on anvil with snapshot, revert and mining on another timestamp, and
    /// checks that the detector finds it with the right depth through the RPC tip source.
    #[tokio::test]
    async fn test_real_reorg_on_anvil_is_detected_through_the_rpc_tip_source() -> anyhow::Result<()> {
        let anvil = create_anvil(None);
        let transport_client = ReqwestTransport::new(anvil.endpoint_url());
        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new(2, 100, 100))
            .transport(transport_client.clone(), transport_client.guess_local());
        let cfg = RpcOperationsConfig {
            chain_id: anvil.chain_id(),
            ..RpcOperationsConfig::default()
        };
        let rpc = RpcOperations::new(rpc_client.clone(), transport_client.client().clone(), cfg, None)?;
        let source = RpcTipSource::new((*rpc.provider).clone());

        let mine = |blocks: u64| {
            let client = rpc_client.clone();
            async move { client.request::<_, ()>("anvil_mine", (blocks,)).await }
        };

        mine(3).await?;
        let snapshot: String = rpc_client.request("evm_snapshot", ()).await?;
        mine(3).await?;

        let (observation, head) = source.observe_with_header().await?;
        let old_head = head.expect("the latest header carries its hashes");
        assert_eq!(old_head.number, observation.latest);

        // Blocks that the detector sees, ending at the old head.
        let mut detector = ReorgDetector::default();
        let seed = source.block_headers(old_head.number - 5, old_head.number).await?;
        assert_eq!(detector.observe(seed[0], &source).await?, ReorgOutcome::Seeded);
        for header in &seed[1..] {
            assert_eq!(detector.observe(*header, &source).await?, ReorgOutcome::Extended);
        }

        // Revert the last 3 blocks and mine 4 blocks with later timestamps, so the hashes differ.
        let reverted: bool = rpc_client.request("evm_revert", (snapshot,)).await?;
        assert!(reverted);
        rpc_client.request::<_, i64>("evm_increaseTime", (60u64,)).await?;
        mine(4).await?;

        let (_, new_head) = source.observe_with_header().await?;
        let new_head = new_head.expect("the latest header carries its hashes");
        assert_eq!(new_head.number, old_head.number + 1);

        let event = match detector.observe(new_head, &source).await? {
            ReorgOutcome::Reorg(event) => *event,
            other => panic!("expected a reorganization, got {other:?}"),
        };
        assert_eq!(event.depth, Some(3));
        assert_eq!(
            event.ancestor.map(|ancestor| ancestor.number),
            Some(old_head.number - 3)
        );
        assert_eq!(event.old_head, old_head);
        assert_eq!(event.new_head, new_head);
        assert_window_valid(&detector);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn test_background_task_reports_reorgs_retries_failures_and_stops() {
        let source = Arc::new(MockSource::default());
        source.set((90..=105).map(|n| forked(n, 100)));
        let (tx, rx) = watch::channel(None);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let task = tokio::spawn(drive(source.clone(), rx, move |event| {
            sink.lock().unwrap().push(*event);
        }));

        for number in 97..=100 {
            tx.send_replace(Some(main(number)));
            sleep(Duration::from_millis(10)).await;
        }
        assert!(events.lock().unwrap().is_empty());

        // The fetch for the gap fails, the head is retried with the next observation.
        source.fail.store(true, Ordering::SeqCst);
        tx.send_replace(Some(forked(103, 100)));
        sleep(Duration::from_millis(10)).await;
        assert!(events.lock().unwrap().is_empty());

        source.fail.store(false, Ordering::SeqCst);
        tx.send_replace(Some(forked(105, 100)));
        sleep(Duration::from_millis(10)).await;
        let events = events.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].ancestor, Some(anc(99)));
        assert_eq!(events[0].depth, Some(1));

        drop(tx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn test_lagging_head_below_the_window_is_never_counted() {
        let source = MockSource::default();
        let mut detector = ReorgDetector::default();
        assert_eq!(
            detector.observe(main(100), &source).await.unwrap(),
            ReorgOutcome::Seeded
        );
        for number in [99, 100, 98, 100, 97] {
            let outcome = detector.observe(main(number), &source).await.unwrap();
            assert_eq!(outcome, ReorgOutcome::Unchanged, "head {number}");
        }
        assert_eq!(detector.window.len(), 1);

        // The same after a gap reset.
        let far = 100 + REORG_WINDOW + 5;
        assert_eq!(
            detector.observe(main(far), &source).await.unwrap(),
            ReorgOutcome::GapReset
        );
        assert_eq!(
            detector.observe(main(far - 1), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        assert_eq!(
            detector.observe(main(far - 7), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        assert_eq!(detector.window.front().copied(), Some(main(far)));
    }

    #[tokio::test]
    async fn test_real_reorg_seen_first_through_a_below_window_head_is_counted_once() {
        let source = MockSource::default();
        source.set((90..=110).map(|n| forked(n, 99)));
        let mut detector = ReorgDetector::default();
        detector.observe(main(100), &source).await.unwrap();

        // A head of the new fork below the window is ignored.
        assert_eq!(
            detector.observe(forked(99, 99), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        // The new fork reaches the window height. Block 99 differs, so the depth is unknown. It counts once.
        let event = reorg(detector.observe(forked(100, 99), &source).await.unwrap());
        assert_eq!((event.ancestor, event.depth), (None, None));
        assert_eq!(
            detector.observe(forked(101, 99), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
        assert_eq!(
            detector.observe(forked(100, 99), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
    }

    #[tokio::test]
    async fn test_one_block_reorg_right_after_the_seed_has_a_known_ancestor() {
        let source = MockSource::default();
        source.set((90..=110).map(|n| forked(n, 100)));
        let mut detector = ReorgDetector::default();
        detector.observe(main(100), &source).await.unwrap();

        // Seen above the head: the walk-back reaches the first stored block.
        let event = reorg(detector.observe(forked(101, 100), &source).await.unwrap());
        assert_eq!(
            event.ancestor,
            Some(BlockRef {
                number: 99,
                hash: hash(99, 0)
            })
        );
        assert_eq!((event.depth, event.window_len), (Some(1), 1));
        assert_window_valid(&detector);
    }

    #[tokio::test]
    async fn test_replacing_all_stored_blocks_is_measured_through_the_first_parent() {
        let source = MockSource::default();
        source.set((0..=300).map(|n| forked(n, 137)));
        let mut detector = ReorgDetector::default();
        for number in 137..137 + REORG_WINDOW {
            detector.observe(main(number), &source).await.unwrap();
        }
        assert_eq!(detector.window.len() as u64, REORG_WINDOW);
        let head = 137 + REORG_WINDOW - 1;

        let event = reorg(detector.observe(forked(head, 137), &source).await.unwrap());
        assert_eq!(
            event.ancestor,
            Some(BlockRef {
                number: 136,
                hash: hash(136, 0)
            })
        );
        assert_eq!(
            (event.depth, event.window_len),
            (Some(REORG_WINDOW), REORG_WINDOW as usize)
        );
        assert_window_valid(&detector);
    }

    #[tokio::test]
    async fn test_gap_of_the_window_size_is_fetched_and_one_more_resets() {
        let source = MockSource::default();
        source.set((90..=300).map(main));
        let mut detector = seeded(&source, 100).await;

        // 64 missing blocks (101..=164).
        assert_eq!(
            detector.observe(main(100 + REORG_WINDOW + 1), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
        assert_eq!(source.fetches(), vec![(101, 164)]);

        // 65 missing blocks.
        let head = detector.window.back().unwrap().number;
        assert_eq!(
            detector.observe(main(head + REORG_WINDOW + 2), &source).await.unwrap(),
            ReorgOutcome::GapReset
        );
        assert_eq!(source.fetches().len(), 1);
    }

    #[tokio::test]
    async fn test_block_numbers_at_the_edge_of_u64_do_not_overflow() {
        let source = MockSource::default();
        let mut detector = ReorgDetector::default();
        detector.observe(main(u64::MAX - 1), &source).await.unwrap();
        assert_eq!(
            detector.observe(main(u64::MAX), &source).await.unwrap(),
            ReorgOutcome::Extended
        );
        assert_eq!(
            detector.observe(main(u64::MAX), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        // Another fork at the maximum height.
        let event = reorg(detector.observe(forked(u64::MAX, u64::MAX), &source).await.unwrap());
        assert_eq!(event.depth, Some(1));

        let mut detector = ReorgDetector::default();
        detector.observe(main(u64::MAX), &source).await.unwrap();
        assert_eq!(
            detector.observe(main(0), &source).await.unwrap(),
            ReorgOutcome::Unchanged
        );
        let mut detector = ReorgDetector::default();
        detector.observe(main(0), &source).await.unwrap();
        assert_eq!(
            detector.observe(main(u64::MAX), &source).await.unwrap(),
            ReorgOutcome::GapReset
        );
    }

    struct HangingSource {
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl TipSource for HangingSource {
        async fn observe(&self) -> Result<TipObservation> {
            Err(RpcError::Other("unused".to_string()))
        }

        async fn block_headers(&self, from: u64, to: u64) -> Result<Vec<BlockHeaderInfo>> {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call == 1 {
                std::future::pending::<()>().await;
            }
            Ok((from..=to).map(main).collect())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_hung_fetch_times_out_and_the_next_head_is_checked() {
        let source = Arc::new(HangingSource { calls: Mutex::new(0) });
        let (tx, rx) = watch::channel(None);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let task = tokio::spawn(drive(source.clone(), rx, move |event| {
            sink.lock().unwrap().push(*event)
        }));

        tx.send_replace(Some(main(100)));
        sleep(Duration::from_millis(10)).await;
        // The gap fetch hangs.
        tx.send_replace(Some(main(103)));
        sleep(Duration::from_millis(10)).await;
        assert_eq!(*source.calls.lock().unwrap(), 1);
        sleep(super::CHECK_TIMEOUT + Duration::from_secs(1)).await;

        // The task is free again: the next head is fetched and extends the window.
        tx.send_replace(Some(main(104)));
        sleep(Duration::from_millis(10)).await;
        assert_eq!(*source.calls.lock().unwrap(), 2);
        assert!(events.lock().unwrap().is_empty());

        drop(tx);
        task.await.unwrap();
    }
}
