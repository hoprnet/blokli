#[cfg(test)]
use std::error::Error as StdError;
#[cfg(test)]
use std::sync::Mutex;
#[cfg(all(feature = "telemetry", not(test)))]
use std::time::{SystemTime, UNIX_EPOCH};
use std::{
    collections::HashSet,
    fmt::Display as FmtDisplay,
    future::{Future, pending},
    path::Path,
    result::Result as StdResult,
    slice::from_ref,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use blokli_chain_rpc::{BlockWithLogs, FilterSet, HoprIndexerRpcOperations};
use blokli_chain_types::AlloyAddressExt;
use blokli_db::{
    BlokliDbGeneralModelOperations, TargetDb,
    api::{errors::DbError, logs::BlokliDbLogOperations},
    info::BlokliDbInfoOperations,
    safe_contracts::BlokliDbSafeContractOperations,
    safe_history::BlokliDbSafeHistoryOperations,
};
use blokli_db_entity::{channel_state, prelude::ChannelState};
use futures::{
    Stream, StreamExt,
    channel::mpsc::channel,
    future::{AbortHandle, abortable},
};
use hopr_bindings::{
    exports::alloy::{primitives::Address as AlloyAddress, rpc::types::Filter, sol_types::SolEvent},
    hopr_token::HoprToken::Approval,
};
#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::primitive::prelude::ToHex;
#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::telemetry::{MultiGauge, MultiHistogram, SimpleCounter, SimpleGauge};
use hopr_types::{
    crypto::types::Hash,
    primitive::prelude::{Address, SerializableLog},
};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, strum::Display,
};
use tokio::{sync::RwLockWriteGuard, time::sleep};
use tracing::{debug, error, info, trace, warn};

use crate::{
    IndexerConfig, IndexerState,
    constants::topics,
    errors::{CoreEthereumIndexerError, Result},
    numeric::{u64_to_i64, u64_to_u32},
    safe_module_refresh::{SAFE_MODULE_LOOKUP_CONCURRENCY, SafeModuleRead, run_safe_module_refresh, store_safe_module},
    safe_owner_refresh::{
        RefreshTimings, SAFE_SNAPSHOT_CONCURRENCY, SafeSnapshotRead, store_safe_owner_snapshot,
        supervise_safe_owner_refresh,
    },
    snapshot::{SnapshotInfo, SnapshotManager},
    traits::{ChainLogHandler, PrefetchedLogData},
    utils::AbortOnDrop,
    verification::{VerificationContext, run_verification},
};

/// Number of not-yet-committed blocks whose chain data the indexer fetches ahead of time.
///
/// Only the read-only RPC lookups overlap: blocks are still stored, processed and committed
/// strictly in canonical order, one database transaction per block.
const BLOCK_PREFETCH_DEPTH: usize = 4;

/// Number of blocks behind the confirmed tip that still sample the head lag.
#[cfg(any(feature = "telemetry", test))]
const HEAD_LAG_SAMPLE_WINDOW: u64 = BLOCK_PREFETCH_DEPTH as u64;

/// Attempts made to mark a committed block's logs as processed before giving up.
///
/// The block's handler transaction has already committed when the flags are written, so a failure
/// here makes the next start replay the whole block. Writing the flags is idempotent and a short
/// logs-database stall is by far the likeliest reason for it to fail, so it is retried first.
const MARK_PROCESSED_ATTEMPTS: u32 = 5;

/// Wait before the first retry of marking logs as processed; it doubles after every failure.
const MARK_PROCESSED_INITIAL_BACKOFF: Duration = Duration::from_millis(200);

/// Attempts made to update the indexed block after a block's writes have completed.
///
/// The writes have already committed when the marker is updated, so a failure leaves the watermark
/// behind them and lets a snapshot cached before the block be reused after it. Updating the marker is
/// idempotent, so it is retried before the failure is counted. The retries run while block
/// processing holds the processing lock that synchronized API reads wait for, so these attempts and
/// their backoff bound how long such a read can stall: five attempts with 200 ms, 400 ms, 800 ms and
/// 1.6 s waits between them (3 s in total), plus whatever each attempt spends waiting for a pooled
/// connection.
const MARK_INDEXED_BLOCK_ATTEMPTS: u32 = 5;

/// Wait before the first retry of the indexed-block update; it doubles after every failure.
#[cfg(not(test))]
const MARK_INDEXED_BLOCK_INITIAL_BACKOFF: Duration = Duration::from_millis(200);

/// Test builds use a short wait so retry-exhaustion tests finish immediately.
#[cfg(test)]
const MARK_INDEXED_BLOCK_INITIAL_BACKOFF: Duration = Duration::from_millis(1);

/// Wait before replaying an atomic log batch that failed with a transient RPC error; it doubles
/// after every failure, up to [`TRANSIENT_RPC_MAX_BACKOFF`].
#[cfg(not(test))]
const TRANSIENT_RPC_INITIAL_BACKOFF: Duration = Duration::from_secs(1);

/// Test builds use a short wait so the batch retry tests finish immediately.
#[cfg(test)]
const TRANSIENT_RPC_INITIAL_BACKOFF: Duration = Duration::from_millis(1);

/// Longest wait between replays of an atomic log batch that keeps failing with a transient RPC
/// error.
const TRANSIENT_RPC_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Runs `operation` until it succeeds, at most `attempts` times, waiting `initial_backoff` after
/// the first failure and twice as long after each further one.
async fn retry_with_backoff<T, E, F, Fut>(attempts: u32, initial_backoff: Duration, mut operation: F) -> StdResult<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = StdResult<T, E>>,
    E: FmtDisplay,
{
    let mut backoff = initial_backoff;
    let mut attempt = 1;

    loop {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if attempt >= attempts => return Err(error),
            Err(error) => {
                warn!(attempt, attempts, %error, ?backoff, "operation failed, retrying");
                sleep(backoff).await;
                backoff = backoff.saturating_mul(2);
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

/// Replays one atomic log batch for as long as it fails with a transient RPC error.
///
/// The lock is released between attempts only when nothing of the block is committed yet
/// (`release_between_attempts`), so a read can capture the watermark of the previous block. The
/// per-log fallback and a reorg-corrected block keep it, because earlier logs or corrective state
/// are already visible. A failed attempt can still have made idempotent in-memory [`IndexerState`]
/// changes - snapshot requests, dirty filters, awaiting-announcement marks - which readers can see
/// between attempts.
///
/// Post-finality verification is checked after the lock is taken again, right before the next
/// attempt: its sticky flag means the index must be rebuilt, so the retry ends with
/// [`CoreEthereumIndexerError::VerificationHalted`] rather than parking here, and the callers' halt
/// paths run.
async fn collect_log_batch<'a, U>(
    logs_handler: &U,
    logs: &[SerializableLog],
    is_synced: bool,
    prefetched: &PrefetchedLogData,
    indexer_state: &'a IndexerState,
    processing_lock: &mut Option<RwLockWriteGuard<'a, ()>>,
    release_between_attempts: bool,
) -> Result<()>
where
    U: ChainLogHandler + Sync,
{
    let mut backoff = TRANSIENT_RPC_INITIAL_BACKOFF;
    let mut attempt = 1_u32;

    loop {
        match logs_handler
            .collect_log_events(logs.to_vec(), is_synced, prefetched.clone())
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) if !is_transient_rpc_error(&error) => return Err(error),
            Err(error) => {
                #[cfg(all(feature = "telemetry", not(test)))]
                if let Some(metric) = METRIC_INDEXER_TRANSIENT_BATCH_RETRIES.as_ref() {
                    metric.increment();
                }

                if backoff < TRANSIENT_RPC_MAX_BACKOFF {
                    warn!(attempt, %error, ?backoff, "transient RPC failure, replaying the log batch");
                } else {
                    error!(
                        attempt,
                        %error,
                        ?backoff,
                        "transient RPC failure, still replaying the log batch at the backoff cap"
                    );
                }

                if release_between_attempts {
                    drop(processing_lock.take());
                }
                sleep(backoff).await;

                // Take the lock again only when the wait released it: a block that keeps the lock
                // still holds the guard, and acquiring a second write guard would deadlock.
                if processing_lock.is_none() {
                    *processing_lock = Some(indexer_state.acquire_processing_lock().await);
                }

                // Re-acquiring can wait behind synchronized readers, so check only now, right
                // before the next attempt: committing after the flag is set would write into an
                // index that must be rebuilt. Report it to the caller, which returns without
                // marking, checksumming or advancing the block and drops the lock.
                if indexer_state.verification_failed() {
                    return Err(CoreEthereumIndexerError::VerificationHalted);
                }
                backoff = backoff.saturating_mul(2).min(TRANSIENT_RPC_MAX_BACKOFF);
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

/// Whether an error is a transient RPC failure, which rolled the batch back and published
/// nothing, so replaying the batch cannot duplicate state.
fn is_transient_rpc_error(error: &CoreEthereumIndexerError) -> bool {
    matches!(error, CoreEthereumIndexerError::RpcError(error) if error.is_transient_transport_error())
}

/// Attempts made to list the Safes pending an owner snapshot when the continuous phase starts.
const PENDING_SAFES_LOOKUP_ATTEMPTS: u32 = 5;

/// Wait before the first retry of the pending Safes lookup; it doubles after every failure.
const PENDING_SAFES_LOOKUP_INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Lists the Safes still missing an owner snapshot (retrying the lookup) and reports each to the refresh task.
///
/// Returns the number of Safes queued, or the last error once the attempts are used up.
async fn queue_pending_safe_owner_snapshots<E, F, Fut>(
    lookup: F,
    state: &IndexerState,
    attempts: u32,
    initial_backoff: Duration,
) -> StdResult<usize, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = StdResult<Vec<Address>, E>>,
    E: FmtDisplay,
{
    let pending = retry_with_backoff(attempts, initial_backoff, lookup).await?;
    let queued = pending.len();
    for safe_address in pending {
        state.mark_safe_owner_snapshot_pending(safe_address);
    }
    Ok(queued)
}

/// Parks the caller forever after post-finality verification found a mismatch.
///
/// If verification did not fail, the function returns at once. The flag is sticky, so a parked
/// caller never continues. The wait never ends, so the process stays alive. The API continues to
/// serve the indexed data until an operator restarts the daemon.
async fn halt_if_verification_failed(indexer_state: &IndexerState, at_block: u64) {
    if !indexer_state.verification_failed() {
        return;
    }

    error!(
        at_block,
        "post-finality verification failed; restore or rebuild the index before resuming"
    );
    pending::<()>().await;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Display)]
pub(crate) enum LogFilterPhase {
    HistoricalDiscovery,
    Continuous,
}

/// Builds the RPC log filter set for the given indexing phase.
///
/// # Errors
///
/// Returns an error when the database cannot read the Safe contract addresses.
pub(crate) async fn generate_log_filters<U, Db>(db: &Db, logs_handler: &U, phase: LogFilterPhase) -> Result<FilterSet>
where
    U: ChainLogHandler,
    Db: BlokliDbSafeContractOperations,
{
    let static_addresses = logs_handler.contract_addresses();
    let addresses_no_token = static_addresses
        .iter()
        .copied()
        .filter(|a| *a != logs_handler.contract_addresses_map().token)
        .collect::<Vec<_>>();

    let mut filter_base_addresses = vec![];
    let mut filter_base_topics = vec![];

    addresses_no_token.iter().for_each(|address| {
        let topics = logs_handler.contract_address_topics(*address);
        if !topics.is_empty() {
            filter_base_addresses.push(AlloyAddress::from_hopr_address(*address));
            filter_base_topics.extend(topics);
        }
    });

    let filter_base = Filter::new()
        .address(filter_base_addresses)
        .event_signature(filter_base_topics);
    let safe_addresses = db.get_safe_contract_addresses(None).await?;
    let safe_filter = (!safe_addresses.is_empty()).then(|| {
        Filter::new()
            .address(
                safe_addresses
                    .iter()
                    .copied()
                    .map(AlloyAddress::from_hopr_address)
                    .collect::<Vec<_>>(),
            )
            .event_signature(topics::safe_contract())
    });
    // Only approvals that an indexed Safe (owner, topic 1) gives to the Channels contract (spender, topic 2).
    let filter_token_approval = (!safe_addresses.is_empty()).then(|| {
        let contracts = logs_handler.contract_addresses_map();
        Filter::new()
            .address(AlloyAddress::from_hopr_address(contracts.token))
            .event_signature(Approval::SIGNATURE_HASH)
            .topic1(
                safe_addresses
                    .iter()
                    .copied()
                    .map(AlloyAddress::from_hopr_address)
                    .map(|address| address.into_word())
                    .collect::<Vec<_>>(),
            )
            .topic2(AlloyAddress::from_hopr_address(contracts.channels).into_word())
    });

    match phase {
        LogFilterPhase::HistoricalDiscovery => Ok(FilterSet {
            all: vec![filter_base.clone()],
            token: vec![],
            no_token: vec![filter_base],
        }),
        LogFilterPhase::Continuous => {
            let mut all_filters = vec![filter_base.clone()];
            if let Some(filter_safe_contract) = safe_filter.clone() {
                all_filters.push(filter_safe_contract);
            }
            if let Some(filter_token_approval) = filter_token_approval.clone() {
                all_filters.push(filter_token_approval);
            }

            let mut no_token_filters = vec![filter_base];
            if let Some(filter_safe_contract) = safe_filter {
                no_token_filters.push(filter_safe_contract);
            }

            Ok(FilterSet {
                all: all_filters,
                token: filter_token_approval.into_iter().collect(),
                no_token: no_token_filters,
            })
        }
    }
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_INDEXER_CURRENT_BLOCK: Option<SimpleGauge> =
        SimpleGauge::new(
            "blokli_indexer_block_number",
            "Current last processed block number by the indexer",
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_block_number", "failed to register telemetry metric")).ok();
    static ref METRIC_INDEXER_CHECKSUM: Option<SimpleGauge> =
        SimpleGauge::new(
            "blokli_indexer_checksum",
            "Contains an unsigned integer that represents the low 32-bits of the Indexer checksum"
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_checksum", "failed to register telemetry metric")).ok();
    static ref METRIC_INDEXER_SYNC_PROGRESS: Option<MultiGauge> =
        MultiGauge::new(
            "blokli_indexer_sync_progress",
            "Sync progress of the indexer",
            &["phase"],
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_sync_progress", "failed to register telemetry metric")).ok();
    static ref METRIC_INDEXER_SYNC_SOURCE: Option<MultiGauge> =
        MultiGauge::new(
            "blokli_indexer_data_source",
            "Current data source of the Indexer",
            &["source"],
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_data_source", "failed to register telemetry metric")).ok();
    static ref METRIC_INDEXER_HEAD_LAG_SECONDS: Option<SimpleGauge> =
        SimpleGauge::new(
            "blokli_indexer_head_lag_seconds",
            "Seconds from block timestamp to commit, sampled near the confirmed tip when the timestamp is cached",
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_head_lag_seconds", "failed to register telemetry metric")).ok();
    static ref METRIC_INDEXER_TRANSIENT_BATCH_RETRIES: Option<SimpleCounter> =
        SimpleCounter::new(
            "blokli_indexer_transient_batch_retries_total",
            "Atomic log batches replayed after a transient RPC failure",
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_transient_batch_retries_total", "failed to register telemetry metric")).ok();


    /// Wall-clock time the indexer spends in each per-block step.
    ///
    /// The historical phases run these steps sequentially, so `rate(..._sum[5m])` per step reads
    /// as the fraction of wall-clock time that step accounts for. Comparing it against
    /// `blokli_rpc_call_time_sec` shows whether a sync is bound by the RPC endpoint or by the
    /// database.
    static ref METRIC_INDEXER_BLOCK_STEP_TIME: Option<MultiHistogram> =
        MultiHistogram::new(
            "blokli_indexer_block_step_time_sec",
            "Wall-clock time spent per block in each indexing step",
            vec![0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0],
            &["step"]
    ).inspect_err(|error| error!(%error, metric = "blokli_indexer_block_step_time_sec", "failed to register telemetry metric")).ok();
}

/// Information about a detected blockchain reorganization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReorgInfo {
    /// The block number where the reorg was detected
    pub detected_at_block: u64,
    /// The range of blocks affected by the reorg (min, max)
    pub affected_block_range: (u64, u64),
    /// Number of logs that were marked as removed
    pub removed_log_count: usize,
}

/// Returns whether a committed block is close enough to the confirmed tip to sample the head lag.
///
/// While the indexer works through a backlog, the confirmed tip is far ahead of the committed
/// block. Only blocks inside the prefetch window of the confirmed tip measure the live head lag.
#[cfg(any(feature = "telemetry", test))]
fn is_near_confirmed_tip(confirmed: u64, block_id: u64) -> bool {
    confirmed.saturating_sub(block_id) <= HEAD_LAG_SAMPLE_WINDOW
}

/// Samples the head lag of a committed block when the block is near the confirmed tip.
///
/// The gauge changes only when it is registered. If a cache entry is missing, the gauge does not
/// change.
#[cfg(feature = "telemetry")]
fn maybe_record_head_lag<T>(rpc: &T, block_id: u64)
where
    T: HoprIndexerRpcOperations + Sync,
{
    if !rpc
        .cached_confirmed_block()
        .is_some_and(|confirmed| is_near_confirmed_tip(confirmed, block_id))
    {
        return;
    }

    #[cfg(not(test))]
    let observed_at_secs = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(now) => now.as_secs(),
        Err(error) => {
            debug!(%error, block_id, "failed to read the wall clock for the head lag sample");
            return;
        }
    };

    #[cfg(test)]
    let observed_at_secs = 0;

    record_indexer_head_lag(rpc.cached_header_timestamp(block_id), observed_at_secs);
}

/// Skips the head lag sample in builds without telemetry.
///
/// These builds have no gauge, so the function makes no RPC call.
#[cfg(not(feature = "telemetry"))]
fn maybe_record_head_lag<T>(_rpc: &T, _block_id: u64)
where
    T: HoprIndexerRpcOperations + Sync,
{
}

/// Records the head lag of a block that the indexer just committed.
///
/// The sample comes after the writes of the block, so it includes the time that the indexer
/// spent on the block. The lag is the wall-clock time minus the header timestamp of the committed
/// block. The caller reads the wall-clock time before the header lookup.
#[cfg(feature = "telemetry")]
fn record_indexer_head_lag(header_timestamp: Option<u64>, observed_at_secs: u64) {
    #[cfg(not(test))]
    if let (Some(metric), Some(header_timestamp)) = (METRIC_INDEXER_HEAD_LAG_SECONDS.as_ref(), header_timestamp) {
        metric.set(observed_at_secs.saturating_sub(header_timestamp) as f64);
    }

    #[cfg(test)]
    let _ = (header_timestamp, observed_at_secs);
}

/// Records how long one per-block indexing step took.
///
/// Steps are recorded separately so a sync can be attributed to the database (`store`, `load`,
/// `process`) or, by comparison with `blokli_rpc_call_time_sec`, to the RPC endpoint.
fn record_block_step(_step: &str, _started: Instant) {
    #[cfg(all(feature = "telemetry", not(test)))]
    if let Some(metric) = METRIC_INDEXER_BLOCK_STEP_TIME.as_ref() {
        metric.observe(&[_step], _started.elapsed().as_secs_f64());
    }
}

#[cfg(any(test, feature = "telemetry"))]
fn checksum_low_32_bits(checksum_hash: &Hash) -> u32 {
    let checksum_bytes: &[u8] = checksum_hash.as_ref();
    checksum_bytes
        .get(checksum_bytes.len().saturating_sub(4)..)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_be_bytes)
        .unwrap_or_default()
}

/// Attempts made at a read that precedes a block's writes before giving up.
///
/// Repeating such a read cannot apply anything twice, and it lets indexing ride out a short
/// database outage - a failover, a momentarily exhausted connection pool - instead of ending the
/// process. The retries run while block processing holds the processing lock that synchronized API
/// reads wait for, so these attempts and their backoff bound how long such a read can stall: four
/// attempts with 500 ms, 1 s and 2 s waits between them (3.5 s in total), plus whatever each
/// attempt spends waiting for a pooled connection.
const PRE_WRITE_READ_ATTEMPTS: u32 = 4;

/// Wait before the first retry of a failed pre-write read; it doubles after every failure.
#[cfg(not(test))]
const PRE_WRITE_READ_INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Test builds use a short wait so retry-exhaustion tests finish immediately.
#[cfg(test)]
const PRE_WRITE_READ_INITIAL_BACKOFF: Duration = Duration::from_millis(1);

#[cfg(test)]
static PRE_WRITE_READ_FAILURES: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());
#[cfg(test)]
static PRE_WRITE_READ_COUNTS: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());

/// Makes the next `failures` processed-log reads of `block_id` fail.
#[cfg(test)]
fn inject_pre_write_read_failures(block_id: u64, failures: u32) {
    let mut injected = PRE_WRITE_READ_FAILURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match injected.iter_mut().find(|(block, _)| *block == block_id) {
        Some((_, remaining)) => *remaining = failures,
        None => injected.push((block_id, failures)),
    }
}

/// Consumes one injected failure for `block_id`, if any is left.
#[cfg(test)]
fn take_pre_write_read_failure(block_id: u64) -> bool {
    let mut injected = PRE_WRITE_READ_FAILURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match injected.iter_mut().find(|(block, _)| *block == block_id) {
        Some((_, remaining)) if *remaining > 0 => {
            *remaining -= 1;
            true
        }
        _ => false,
    }
}

/// Counts one processed-log read attempt for `block_id`.
#[cfg(test)]
fn record_pre_write_read_attempt(block_id: u64) {
    let mut counts = PRE_WRITE_READ_COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match counts.iter_mut().find(|(block, _)| *block == block_id) {
        Some((_, attempts)) => *attempts += 1,
        None => counts.push((block_id, 1)),
    }
}

/// Returns how often the processed-log read of `block_id` was attempted.
#[cfg(test)]
fn pre_write_read_attempts(block_id: u64) -> u32 {
    PRE_WRITE_READ_COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(block, _)| *block == block_id)
        .map(|(_, attempts)| *attempts)
        .unwrap_or_default()
}

/// Indexer
///
/// Accepts the RPC operational functionality [blokli_chain_rpc::HoprIndexerRpcOperations]
/// and provides the indexing operation resulting in and output of
/// [blokli_chain_types::chain_events::SignificantChainEvent] streamed outside the indexer by the unbounded channel.
///
/// The roles of the indexer:
/// 1. prime the RPC endpoint
/// 2. request an RPC stream of changes to process
/// 3. process block and log stream
/// 4. ensure finalization by postponing processing until the head is far enough
/// 5. store relevant data into the DB
/// 6. pass the processing on to the business logic
#[derive(Debug, Clone)]
pub struct Indexer<T, U, Db>
where
    T: HoprIndexerRpcOperations + Send + 'static,
    U: ChainLogHandler + Send + 'static,
    Db: BlokliDbGeneralModelOperations
        + BlokliDbInfoOperations
        + BlokliDbLogOperations
        + BlokliDbSafeContractOperations
        + BlokliDbSafeHistoryOperations
        + Clone
        + Send
        + Sync
        + 'static,
{
    rpc: Option<T>,
    db_processor: Option<U>,
    db: Db,
    cfg: IndexerConfig,
    indexer_state: IndexerState,
    // If true (default), the indexer will panic if the event stream is terminated.
    // Setting it to false is useful for testing.
    panic_on_completion: bool,
}

impl<T, U, Db> Indexer<T, U, Db>
where
    T: HoprIndexerRpcOperations + Sync + Send + 'static,
    U: ChainLogHandler + Send + Sync + 'static,
    Db: BlokliDbGeneralModelOperations
        + BlokliDbInfoOperations
        + BlokliDbLogOperations
        + BlokliDbSafeContractOperations
        + BlokliDbSafeHistoryOperations
        + Clone
        + Send
        + Sync
        + 'static,
{
    pub fn new(rpc: T, db_processor: U, db: Db, cfg: IndexerConfig, indexer_state: IndexerState) -> Self {
        Self {
            rpc: Some(rpc),
            db_processor: Some(db_processor),
            db,
            cfg,
            indexer_state,
            panic_on_completion: true,
        }
    }

    /// Disables the panic on completion.
    pub fn without_panic_on_completion(mut self) -> Self {
        self.panic_on_completion = false;
        self
    }

    pub async fn start(mut self) -> Result<AbortHandle>
    where
        T: HoprIndexerRpcOperations + 'static,
        U: ChainLogHandler + 'static,
        Db: BlokliDbGeneralModelOperations
            + BlokliDbInfoOperations
            + BlokliDbLogOperations
            + BlokliDbSafeContractOperations
            + BlokliDbSafeHistoryOperations
            + Clone
            + Send
            + Sync
            + 'static,
    {
        if self.rpc.is_none() || self.db_processor.is_none() {
            return Err(CoreEthereumIndexerError::ProcessError(
                "indexer cannot start, missing components".into(),
            ));
        }

        info!("Starting chain indexing");

        // If a mismatch is not resolved, do not start fast sync or historical replay. This also
        // applies when verification is now disabled. Return normally so that the daemon can serve
        // /readyz.
        if let Some(from) = self.db.verification_failed_at().await? {
            self.indexer_state.mark_verification_failed();
            error!(
                from,
                "index halted by post-finality verification; restore or rebuild the index"
            );
            return Ok(AbortHandle::new_pair().0);
        }

        let rpc = self
            .rpc
            .take()
            .ok_or_else(|| CoreEthereumIndexerError::ProcessError("indexer RPC is missing".into()))?;
        let logs_handler = Arc::new(
            self.db_processor
                .take()
                .ok_or_else(|| CoreEthereumIndexerError::ProcessError("indexer log handler is missing".into()))?,
        );
        let db = self.db.clone();
        let panic_on_completion = self.panic_on_completion;

        let address_topics = Self::generate_address_topics(&logs_handler);

        // Check that the contract addresses and topics are consistent with what is in the logs DB,
        // or if the DB is empty, prime it with the given addresses and topics.
        db.ensure_logs_origin(address_topics.clone())
            .await
            .map_err(|error| match error {
                DbError::InconsistentLogs => CoreEthereumIndexerError::ProcessError(
                    "the logs database does not match the configured contracts (for example, a StakeFactory release \
                     was added or changed on an existing database); wipe the indexer databases and re-sync"
                        .into(),
                ),
                other => other.into(),
            })?;

        let is_synced = Arc::new(AtomicBool::new(false));
        let chain_head = Arc::new(AtomicU64::new(0));

        // update the chain head once at startup to get a reference for initial syncing
        // progress calculation
        debug!("Updating chain head at indexer startup");
        Self::update_chain_head(&rpc, chain_head.clone()).await;

        // First, check whether fast sync is enabled and can be performed.
        // If so:
        //   1. Download the snapshot if the logs database is empty and the snapshot is enabled
        //   2. Delete the existing indexed data
        //   3. Reset fast sync progress
        //   4. Run the fast sync process until completion
        //   5. Finally, starting the rpc indexer.
        let fast_sync_configured = self.cfg.fast_sync;
        let index_empty = self.db.index_is_empty().await?;

        // Pre-start operations to ensure the indexer is ready, including snapshot fetching
        self.pre_start().await?;

        // Re-check the origin after pre-start. Importing a logs snapshot replaces the log and
        // topic tables wholesale, discarding whatever was primed above, and indexing then resumes
        // from the snapshot's watermark. A snapshot that does not cover every configured contract
        // would therefore skip that contract's entire pre-watermark history with no other symptom.
        // For Curvy that is unrecoverable rather than merely incomplete: dense leaf indices are a
        // function of every preceding note, so missing history yields a tree whose roots disagree
        // with the aggregator's, surfacing only when a wallet's witness fails to verify. The
        // address/topic set is derived from the enabled contracts, so this is inert unless a
        // configured contract is genuinely absent from the snapshot.
        db.ensure_logs_origin(address_topics).await?;

        #[derive(PartialEq, Eq)]
        enum FastSyncMode {
            None,
            FromScratch,
            Continue,
        }

        let will_perform_fast_sync = match (fast_sync_configured, index_empty) {
            (true, false) => {
                info!(
                    "Fast sync is enabled, but the index database is not empty. Fast sync will continue on existing \
                     unprocessed logs."
                );
                FastSyncMode::Continue
            }
            (false, true) => {
                // Check if ANY blocks have been indexed before wiping state
                let last_indexed = self.db.get_indexer_state_info(None).await?.latest_block_number;

                if last_indexed == 0 {
                    info!("Fast sync is disabled, index database is empty, starting fresh sync.");
                    // Clean the last processed log from the Log DB, to allow full resync
                    self.db.clear_index_db(None).await?;
                    self.db.set_logs_unprocessed(None, None).await?;
                } else {
                    info!(
                        last_indexed_block = last_indexed,
                        "Fast sync is disabled, index database is empty but blocks have been indexed. Continuing \
                         normal sync."
                    );
                    // Don't wipe state - blocks have been processed
                }
                FastSyncMode::None
            }
            (false, false) => {
                info!("Fast sync is disabled and the index database is not empty. Continuing normal sync.");
                FastSyncMode::None
            }
            (true, true) => {
                info!("Fast sync is enabled, starting the fast sync process");
                // To ensure a proper state, reset any auxiliary data in the database
                self.db.clear_index_db(None).await?;
                self.db.set_logs_unprocessed(None, None).await?;
                FastSyncMode::FromScratch
            }
        };

        let (mut tx, mut rx) = channel::<()>(1);

        // Perform the fast-sync if requested
        if FastSyncMode::None != will_perform_fast_sync {
            let processed = match will_perform_fast_sync {
                FastSyncMode::FromScratch => None,
                FastSyncMode::Continue => Some(false),
                _ => unreachable!(),
            };

            #[cfg(all(feature = "telemetry", not(test)))]
            {
                if let Some(metric) = METRIC_INDEXER_SYNC_SOURCE.as_ref() {
                    metric.set(&["fast-sync"], 1.0);
                    metric.set(&["rpc"], 0.0);
                }
            }

            let log_block_numbers = self.db.get_logs_block_numbers(None, None, processed).await?;
            let _first_log_block_number = log_block_numbers.first().copied().unwrap_or(0);
            let _head = chain_head.load(Ordering::Relaxed);
            for block_number in log_block_numbers {
                debug!(
                    block_number,
                    first_log_block_number = _first_log_block_number,
                    head = _head,
                    "computing processed logs"
                );
                // Do not pollute the logs with the fast-sync progress
                Self::process_block_by_id(
                    &db,
                    &logs_handler,
                    block_number,
                    is_synced.load(Ordering::Relaxed),
                    &self.indexer_state,
                )
                .await?;

                // Post-finality verification can fail while a batch waits to retry. Stop the fast
                // sync; the historical or continuous halt path then parks the indexer.
                if self.indexer_state.verification_failed() {
                    break;
                }

                #[cfg(all(feature = "telemetry", not(test)))]
                {
                    let progress =
                        (block_number - _first_log_block_number) as f64 / (_head - _first_log_block_number) as f64;
                    if let Some(metric) = METRIC_INDEXER_SYNC_PROGRESS.as_ref() {
                        metric.set(&["fast_sync"], progress);
                    }
                }
            }
        }

        info!("Building rpc indexer background process");

        let next_block_to_process = if let Some(last_log) = self.db.get_last_checksummed_log().await? {
            let checksum = last_log
                .checksum
                .ok_or_else(|| CoreEthereumIndexerError::ProcessError("last checksummed log has no checksum".into()))?;
            info!(
                start_block = last_log.block_number,
                start_checksum = checksum,
                "Loaded indexer state",
            );

            if self.cfg.start_block_number < last_log.block_number {
                // If some prior indexing took place already, avoid reprocessing
                last_log.block_number + 1
            } else {
                self.cfg.start_block_number
            }
        } else {
            // No checksummed logs - check if any blocks have been indexed
            let last_indexed = self.db.get_indexer_state_info(None).await?.latest_block_number;
            if last_indexed > 0 {
                info!(
                    start_block = last_indexed,
                    "Resuming from last indexed block (no checksummed logs found)",
                );
                u64::from(last_indexed) + 1
            } else {
                self.cfg.start_block_number
            }
        };

        info!(next_block_to_process, "Indexer start point");

        let last_indexed_at_startup = u64::from(self.db.get_indexer_state_info(None).await?.latest_block_number);

        let indexer_state = self.indexer_state.clone();
        let tip_updates = if self.cfg.verify_finalized {
            rpc.subscribe_tip()
        } else {
            info!("post-finality verification is disabled by configuration");
            None
        };
        // The indexer never indexes blocks below the configured start, so verification never checks them.
        let verification_floor = self.cfg.start_block_number.saturating_sub(1);
        let verification_db = db.clone();
        let verification_handler = logs_handler.clone();
        let verification_state = indexer_state.clone();
        let (indexing_process, indexing_abort_handle) = abortable(async move {
            // The verification task, the indexing loop and the Safe owner refresh task share this client.
            let rpc = Arc::new(rpc);
            let verification_guard = tip_updates.map(|tip_updates| {
                let rpc_for_verification = rpc.clone();
                AbortOnDrop(tokio::spawn(async move {
                    run_verification(
                        tip_updates,
                        rpc_for_verification.as_ref(),
                        VerificationContext {
                            db: verification_db,
                            logs_handler: verification_handler,
                            indexer_state: verification_state,
                            last_indexed_at_startup,
                            floor: verification_floor,
                            round_updates: None,
                        },
                    )
                    .await;
                }))
            });
            if verification_guard.is_none() {
                debug!("chain tip tracking is unavailable, post-finality verification is off");
            }

            // Update the chain head once again
            debug!("Updating chain head at indexer startup");
            let historical_sync_head = Self::update_chain_head(&rpc, chain_head.clone()).await;

            #[cfg(all(feature = "telemetry", not(test)))]
            {
                if let Some(metric) = METRIC_INDEXER_SYNC_SOURCE.as_ref() {
                    metric.set(&["fast-sync"], 0.0);
                    metric.set(&["rpc"], 1.0);
                }
                if let Some(metric) = METRIC_INDEXER_SYNC_PROGRESS.as_ref() {
                    metric.set(&[&LogFilterPhase::HistoricalDiscovery.to_string()], 0.0);
                    metric.set(&[&LogFilterPhase::Continuous.to_string()], 0.0);
                }
            }

            let mut stream_start_block = next_block_to_process;

            if stream_start_block <= historical_sync_head {
                let historical_sync_head_u32 = match u64_to_u32(historical_sync_head, "block_number") {
                    Ok(block_number) => block_number,
                    Err(error) => {
                        error!(
                            historical_sync_head,
                            %error,
                            "historical sync head does not fit into u32, terminating indexer task"
                        );
                        return;
                    }
                };

                info!(
                    start_block = stream_start_block,
                    end_block = historical_sync_head,
                    "Starting historical discovery phase (Safe discovery only, no Safe log filters)"
                );
                if let Err(error) = Self::run_historical_phase(
                    &rpc,
                    &db,
                    &logs_handler,
                    &indexer_state,
                    stream_start_block,
                    historical_sync_head,
                    LogFilterPhase::HistoricalDiscovery,
                    "discover-safes",
                )
                .await
                {
                    error!(%error, "historical discovery phase failed");
                    return;
                }

                if indexer_state.verification_failed() {
                    let _ = tx.try_send(());
                    halt_if_verification_failed(&indexer_state, historical_sync_head).await;
                }

                let checksum = match db.update_logs_checksums().await {
                    Ok(checksum) => checksum,
                    Err(error) => {
                        error!(%error, "historical sync checksum finalization failed");
                        return;
                    }
                };
                if let Err(error) = db.set_indexer_state_info(None, historical_sync_head_u32).await {
                    error!(%error, "historical sync state finalization failed");
                    return;
                }

                info!(
                    latest_block = historical_sync_head,
                    checksum = %checksum,
                    "Historical sync phases completed successfully"
                );

                stream_start_block = historical_sync_head.saturating_add(1);
            }

            is_synced.store(true, Ordering::Relaxed);

            if let Err(error) = tx.try_send(()) {
                error!(%error, "failed to notify about achieving indexer synchronization")
            }
            #[cfg(all(feature = "telemetry", not(test)))]
            if let Some(metric) = METRIC_INDEXER_SYNC_PROGRESS.as_ref() {
                metric.set(&[&LogFilterPhase::Continuous.to_string()], 1.0);
            }
            let mut safe_filter_epoch = indexer_state.safe_filter_epoch();

            // Owners and threshold come from the chain. The refresh runs as its own task and only performs
            // RPC reads; this loop lists the pending Safes, stores the results between blocks and reports
            // Safes that need another read (see `safe_owner_refresh`). The task lives as long as this one.
            let refresh_goal_block = stream_start_block.saturating_sub(1);
            let latest_processed_block = Arc::new(AtomicU64::new(refresh_goal_block));
            let (snapshot_tx, mut snapshot_rx) = channel::<SafeSnapshotRead>(SAFE_SNAPSHOT_CONCURRENCY * 2);
            // The lookup of the Safes to refresh is retried; if it keeps failing the phase fails below, because
            // nothing rescans later and Safes whose owners changed during downtime would stay stale.
            let mut startup_failure: Option<String> = None;
            let mut owner_refresh_guard = {
                match queue_pending_safe_owner_snapshots(
                    || db.get_safes_pending_owner_snapshot(None, refresh_goal_block),
                    &indexer_state,
                    PENDING_SAFES_LOOKUP_ATTEMPTS,
                    PENDING_SAFES_LOOKUP_INITIAL_BACKOFF,
                )
                .await
                {
                    Ok(queued) => {
                        info!(
                            safes = queued,
                            snapshot_block = refresh_goal_block,
                            "Safes pending an owner snapshot"
                        );
                        Some(AbortOnDrop(tokio::spawn(supervise_safe_owner_refresh(
                            rpc.clone(),
                            indexer_state.clone(),
                            latest_processed_block.clone(),
                            snapshot_tx,
                            RefreshTimings::default(),
                        ))))
                    }
                    Err(error) => {
                        startup_failure = Some(format!("failed to list Safes pending an owner snapshot: {error}"));
                        None
                    }
                }
            };

            // Modules of Safes discovered by a registration are looked up the same way (see `safe_module_refresh`).
            // The Safes that still have none are handed over at every start, which also covers historical sync.
            let (module_tx, mut module_rx) = channel::<SafeModuleRead>(SAFE_MODULE_LOOKUP_CONCURRENCY);
            let mut module_refresh_guard = match retry_with_backoff(
                PENDING_SAFES_LOOKUP_ATTEMPTS,
                PENDING_SAFES_LOOKUP_INITIAL_BACKOFF,
                || db.get_safes_without_module(None),
            )
            .await
            {
                Ok(safes) => {
                    info!(safes = safes.len(), "Safes without a module");
                    Some(AbortOnDrop(tokio::spawn(run_safe_module_refresh(
                        rpc.clone(),
                        indexer_state.clone(),
                        safes,
                        module_tx,
                        RefreshTimings::default(),
                    ))))
                }
                Err(error) => {
                    startup_failure.get_or_insert(format!("failed to list Safes without a module: {error}"));
                    None
                }
            };

            // Reason why the continuous phase stopped, if it stopped because of a failure.
            // A failure here must not leave the process running without an indexer, so it is
            // funnelled into the same termination handling as an exhausted event stream.
            let termination_reason: Option<String> = 'stream_refresh: loop {
                if let Some(reason) = startup_failure.take() {
                    break 'stream_refresh Some(reason);
                }
                let log_filters = match Self::generate_log_filters(&db, &logs_handler, LogFilterPhase::Continuous).await
                {
                    Ok(log_filters) => log_filters,
                    Err(error) => {
                        break 'stream_refresh Some(format!("failed to construct continuous log filters: {error}"));
                    }
                };
                let block_stream = match rpc.try_stream_logs(stream_start_block, log_filters, true) {
                    Ok(block_stream) => block_stream,
                    Err(error) => {
                        break 'stream_refresh Some(format!("failed to construct continuous block stream: {error}"));
                    }
                };
                let mut event_stream = Box::pin(Self::prefetch_block_data(&logs_handler, block_stream, true));

                loop {
                    if indexer_state.verification_failed() {
                        // Dropping the guards aborts the Safe owner and module refresh tasks.
                        drop(owner_refresh_guard.take());
                        drop(module_refresh_guard.take());
                        halt_if_verification_failed(&indexer_state, stream_start_block).await;
                    }

                    let (block, prefetched) = tokio::select! {
                        item = event_stream.next() => match item {
                            Some(item) => item,
                            None => break,
                        },
                        read = snapshot_rx.next() => {
                            match read {
                                Some(read) => store_safe_owner_snapshot(&db, &indexer_state, read).await,
                                // The supervisor only ends when it gave up restarting the task. Without the
                                // refresh, Safes would silently keep missing owners: fail like any other
                                // unrecoverable indexer failure.
                                None => {
                                    error!("Safe owner refresh task has stopped");
                                    break 'stream_refresh Some("the Safe owner refresh task has stopped".into());
                                }
                            }
                            continue;
                        }
                        read = module_rx.next() => {
                            let Some(read) = read else {
                                error!("Safe module lookup task has stopped");
                                break 'stream_refresh Some("the Safe module lookup task has stopped".into());
                            };
                            store_safe_module(&db, &indexer_state, read).await;
                            continue;
                        }
                    };

                    let store_started = Instant::now();
                    if let Err(error) = Self::store_block_logs(&db, &logs_handler, &block).await {
                        break 'stream_refresh Some(format!(
                            "failed to store logs of live block {}: {error}",
                            block.block_id
                        ));
                    }
                    record_block_step("store", store_started);

                    let process_started = Instant::now();
                    let processed = Self::process_block(
                        &db,
                        &logs_handler,
                        block.clone(),
                        false,
                        true,
                        &indexer_state,
                        true,
                        prefetched,
                    )
                    .await;
                    record_block_step("process", process_started);

                    if indexer_state.verification_failed() {
                        // The top of the loop drops the refresh guards and parks.
                        continue;
                    }

                    if processed.is_some() {
                        maybe_record_head_lag(rpc.as_ref(), block.block_id);
                    }

                    stream_start_block = block.block_id.saturating_add(1);
                    latest_processed_block.store(block.block_id, Ordering::Relaxed);

                    let latest_safe_filter_epoch = indexer_state.safe_filter_epoch();
                    if latest_safe_filter_epoch != safe_filter_epoch {
                        safe_filter_epoch = latest_safe_filter_epoch;
                        info!(
                            next_block = stream_start_block,
                            safe_filter_epoch, "Refreshing RPC log filters after Safe discovery"
                        );
                        continue 'stream_refresh;
                    }
                }

                break 'stream_refresh None;
            };

            match termination_reason {
                Some(reason) => {
                    error!(reason, "Indexer has terminated due to an unrecoverable failure");
                    if panic_on_completion {
                        panic!("Indexer has terminated due to an unrecoverable failure: {reason}");
                    }
                }
                None => {
                    if panic_on_completion {
                        panic!(
                            "Indexer event stream has been terminated. This error may be caused by a failed RPC \
                             connection."
                        );
                    }
                }
            }
        });
        let _indexing_task = tokio::spawn(indexing_process);

        if rx.next().await.is_some() {
            Ok(indexing_abort_handle)
        } else {
            Err(crate::errors::CoreEthereumIndexerError::ProcessError(
                "Error during indexing start".into(),
            ))
        }
    }

    pub async fn pre_start(&self) -> Result<()> {
        let fast_sync_configured = self.cfg.fast_sync;
        let index_empty = self.db.index_is_empty().await?;

        // Check if we need to download snapshot before fast sync
        let logs_db_has_data = self.has_logs_data().await?;

        if fast_sync_configured && index_empty && !logs_db_has_data && self.cfg.enable_logs_snapshot {
            info!("Logs database is empty, attempting to download logs snapshot...");

            self.download_snapshot().await.map(|snapshot_info| {
                info!(snapshot_info = ?snapshot_info, "logs snapshot downloaded successfully");
            })?;
        }

        // Initialize channel closure grace period from contract
        if let Some(rpc) = &self.rpc {
            info!("Fetching channel closure grace period from contract...");
            match rpc.get_channel_closure_notice_period().await {
                Ok(period) => {
                    let seconds = period.as_secs();
                    match self.db.set_channel_closure_grace_period(None, seconds).await {
                        Ok(_) => {
                            info!(seconds, "channel closure grace period initialized");
                        }
                        Err(e) => {
                            warn!(error = %e, "failed to store channel closure grace period, continuing startup");
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        "Failed to fetch channel closure grace period from contract: {}. Continuing startup.",
                        e
                    );
                }
            }
        }

        Ok(())
    }

    /// # Returns
    /// * `Vec<(Address, Hash)>` - Address-topic pairs used to validate/prime the logs DB origin metadata.
    fn generate_address_topics(logs_handler: &U) -> Vec<(Address, Hash)> {
        let static_addresses = logs_handler.contract_addresses();
        let mut address_topics = vec![];

        static_addresses
            .iter()
            .copied()
            .filter(|a| *a != logs_handler.contract_addresses_map().token)
            .for_each(|address| {
                let topics = logs_handler.contract_address_topics(address);
                if !topics.is_empty() {
                    for topic in topics.iter() {
                        address_topics.push((address, Hash::from(topic.0)))
                    }
                }
            });

        address_topics
    }

    /// Generate log filters for the requested indexing phase.
    ///
    /// # Filter categories
    /// * `all` contains every active filter.
    /// * `token` contains owner-filtered token Approval filters.
    /// * `no_token` contains non-token filters for historical discovery.
    async fn generate_log_filters(db: &Db, logs_handler: &U, phase: LogFilterPhase) -> Result<FilterSet> {
        generate_log_filters(db, logs_handler, phase).await
    }

    /// Wraps a stream of blocks so that each block's chain data is fetched ahead of its turn.
    ///
    /// Up to [`BLOCK_PREFETCH_DEPTH`] blocks are pre-fetched concurrently, but items are yielded
    /// strictly in stream order. Only the read-only RPC lookups are pipelined: the consumer still
    /// stores, processes and commits one block at a time, in canonical order, each in its own
    /// database transaction. Reorg detection, failure handling and ordering are therefore
    /// unaffected — a pre-fetch that fails simply yields no entry and is retried inline.
    fn prefetch_block_data<'a, S>(
        logs_handler: &'a U,
        blocks: S,
        is_synced: bool,
    ) -> impl Stream<Item = (BlockWithLogs, PrefetchedLogData)> + 'a
    where
        S: Stream<Item = BlockWithLogs> + 'a,
        U: ChainLogHandler,
    {
        blocks
            .map(move |block| async move {
                let logs = block.logs.iter().cloned().collect::<Vec<_>>();
                let prefetched = logs_handler.prefetch_log_data(&logs, is_synced).await;
                (block, prefetched)
            })
            .buffered(BLOCK_PREFETCH_DEPTH)
    }

    /// Processes a block by its ID.
    ///
    /// This function retrieves logs for the given block ID and processes them using the database
    /// and log handler.
    ///
    /// # Arguments
    ///
    /// * `db` - The database operations handler.
    /// * `logs_handler` - The database log handler.
    /// * `block_id` - The ID of the block to process.
    ///
    /// # Returns
    ///
    /// A `Result` containing an Option with unit type if the operation succeeds or an error if it fails.
    async fn process_block_by_id(
        db: &Db,
        logs_handler: &U,
        block_id: u64,
        is_synced: bool,
        indexer_state: &IndexerState,
    ) -> crate::errors::Result<Option<()>>
    where
        U: ChainLogHandler + 'static,
        Db: BlokliDbLogOperations + 'static,
    {
        let load_started = Instant::now();
        let logs = db.get_logs(Some(block_id), Some(0)).await?;
        let mut block = BlockWithLogs {
            block_id,
            ..Default::default()
        };

        for log in logs {
            if log.block_number == block_id {
                block.logs.insert(log);
            } else {
                error!(
                    expected = block_id,
                    actual = log.block_number,
                    "block number mismatch in logs from database"
                );
                panic!("block number mismatch in logs from database")
            }
        }

        record_block_step("load", load_started);

        let process_started = Instant::now();
        let result = Self::process_block(
            db,
            logs_handler,
            block,
            true,
            is_synced,
            indexer_state,
            true,
            PrefetchedLogData::default(),
        )
        .await;
        record_block_step("process", process_started);

        Ok(result)
    }

    async fn store_block_logs(db: &Db, logs_handler: &U, block: &BlockWithLogs) -> Result<()>
    where
        U: ChainLogHandler + 'static,
        Db: BlokliDbLogOperations + 'static,
    {
        debug!(%block, "storing logs from block");
        let logs_vec = block
            .logs
            .clone()
            .into_iter()
            .filter(|log| log.address != logs_handler.contract_addresses_map().token)
            .collect::<Vec<_>>();

        db.store_logs(logs_vec).await.map_err(|error| {
            CoreEthereumIndexerError::ProcessError(format!(
                "failed to store logs from block {}: {error}",
                block.block_id
            ))
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_historical_phase(
        rpc: &T,
        db: &Db,
        logs_handler: &U,
        indexer_state: &IndexerState,
        start_block: u64,
        end_block: u64,
        filter_phase: LogFilterPhase,
        phase_name: &str,
    ) -> Result<()>
    where
        T: HoprIndexerRpcOperations + 'static,
        U: ChainLogHandler + 'static,
        Db: BlokliDbLogOperations + 'static,
    {
        if start_block > end_block {
            return Ok(());
        }

        let log_filters = Self::generate_log_filters(db, logs_handler, filter_phase).await?;
        if log_filters.no_token.is_empty() {
            info!(
                phase = phase_name,
                "Skipping historical phase because no filters are active"
            );
            return Ok(());
        }

        let block_stream = rpc.try_stream_logs(start_block, log_filters, false)?;
        let mut event_stream = Box::pin(Self::prefetch_block_data(logs_handler, block_stream, false));

        while let Some((block, prefetched)) = event_stream.next().await {
            if block.block_id > end_block {
                break;
            }

            if indexer_state.verification_failed() {
                return Ok(());
            }

            let store_started = Instant::now();
            Self::store_block_logs(db, logs_handler, &block).await?;
            record_block_step("store", store_started);

            let process_started = Instant::now();
            Self::process_block(
                db,
                logs_handler,
                block.clone(),
                false,
                false,
                indexer_state,
                false,
                prefetched,
            )
            .await;
            record_block_step("process", process_started);

            // Verification failed while the block waited to retry. Leave the phase so the startup
            // check signals the waiting `start` and parks.
            if indexer_state.verification_failed() {
                return Ok(());
            }

            let progress = if end_block == start_block {
                100_f64
            } else {
                ((block.block_id.saturating_sub(start_block)) as f64 / (end_block.saturating_sub(start_block)) as f64)
                    * 100_f64
            };
            #[cfg(all(feature = "telemetry", not(test)))]
            {
                if let Some(metric) = METRIC_INDEXER_SYNC_PROGRESS.as_ref() {
                    metric.set(&[&filter_phase.to_string()], progress / 100_f64);
                }
            }
            info!(
                phase = phase_name,
                progress,
                block = block.block_id,
                end_block,
                "Historical sync phase progress"
            );

            if block.block_id >= end_block {
                break;
            }
        }

        Ok(())
    }

    /// Processes a block and its logs.
    ///
    /// This function processes the block logs and updates the database.
    /// Events are published internally via IndexerState event bus.
    ///
    /// # Arguments
    ///
    /// * `db` - The database operations handler.
    /// * `logs_handler` - The database log handler.
    /// * `block` - The block with logs to process.
    /// * `fetch_checksum_from_db` - A boolean indicating whether to fetch the checksum from the database.
    ///
    /// # Returns
    ///
    /// An Option with unit type if the operation succeeds.
    #[allow(clippy::too_many_arguments)]
    async fn process_block(
        db: &Db,
        logs_handler: &U,
        block: BlockWithLogs,
        fetch_checksum_from_db: bool,
        is_synced: bool,
        indexer_state: &IndexerState,
        finalize_block: bool,
        prefetched: PrefetchedLogData,
    ) -> Option<()>
    where
        U: ChainLogHandler + 'static,
        Db: BlokliDbLogOperations + 'static,
    {
        let mut processing_lock = Some(indexer_state.acquire_processing_lock().await);
        let block_id = block.block_id;
        let block_id_u32 = match u64_to_u32(block_id, "block_number") {
            Ok(block_number) => block_number,
            Err(error) => {
                error!(block_id, %error, "failed to convert block id to u32, skipping block");
                return None;
            }
        };
        let log_count = block.logs.len();
        debug!(block_id, "processing events");

        // Whether corrective state was written at this block before its logs are dispatched. Such
        // state is not covered by a watermark captured during a retry, so the lock stays held.
        let mut reorg_corrected = false;

        // Check for blockchain reorganization before processing logs
        if let Some(reorg_info) = Self::detect_reorg(&block) {
            error!(
                block_id = reorg_info.detected_at_block,
                affected_blocks = ?reorg_info.affected_block_range,
                removed_logs = reorg_info.removed_log_count,
                "Blockchain reorganization detected"
            );

            // Handle the reorg by inserting corrective channel states
            // Use the current block as the canonical block for corrective states
            match Self::handle_reorg(logs_handler, db, &reorg_info, block_id, indexer_state).await {
                Ok(corrected_count) => {
                    reorg_corrected = true;
                    info!(
                        block_id,
                        corrected_channels = corrected_count,
                        "Successfully handled blockchain reorganization"
                    );
                }
                Err(error) => {
                    error!(
                        block_id,
                        %error,
                        "Failed to handle blockchain reorganization, panicking to prevent data corruption"
                    );
                    panic!("Failed to handle blockchain reorganization: {error}");
                }
            }
        }

        let mut logs_to_process = Vec::new();

        // A log that has already been applied to the index must not be applied again: replaying it
        // re-runs handler writes whose idempotency is only as good as each handler's conflict
        // handling. Blocks are re-delivered routinely - the historical phases re-stream their whole
        // range after any interrupted run, and fast sync replays every log of a block that holds a
        // single unprocessed one - so the processed flag is the only thing that makes those replays
        // cheap and safe. Logs that were never stored (token logs are filtered out of the logs DB)
        // are absent from the set and are therefore dispatched, as before, and so is a log that a
        // reorganisation put at the position of one already applied: the identity carries the block
        // hash precisely so the canonical replacement is not mistaken for what it replaces.
        let processed_logs = if block.logs.is_empty() {
            HashSet::new()
        } else {
            match retry_with_backoff(PRE_WRITE_READ_ATTEMPTS, PRE_WRITE_READ_INITIAL_BACKOFF, || async {
                #[cfg(test)]
                {
                    record_pre_write_read_attempt(block_id);
                    if take_pre_write_read_failure(block_id) {
                        return Err(DbError::General("injected pre-write read failure".to_string()));
                    }
                }
                db.get_processed_log_identities(block_id).await
            })
            .await
            {
                Ok(identities) => identities,
                Err(error) => {
                    // The logs DB is unreachable; dispatching now would mean marking the logs as
                    // processed right after, which would fail the same way.
                    error!(block_id, %error, "failed to load processed log identities, panicking to prevent double-processing");
                    panic!("failed to load processed log identities, panicking to prevent double-processing")
                }
            }
        };

        // FIXME: The block indexing and marking as processed should be done in a single
        // transaction. This is difficult since currently this would be across databases.
        // Process all logs - events are published internally via IndexerState
        for log in block.logs.clone() {
            if processed_logs.contains(&(log.tx_index, log.log_index, log.block_hash)) {
                debug!(
                    block_id = log.block_number,
                    tx_index = log.tx_index,
                    log_index = %log.log_index,
                    "skipping log already marked as processed"
                );
                continue;
            }
            if log.removed || !logs_handler.should_process_log(&log) {
                debug!(
                    block_id = log.block_number,
                    tx_index = log.tx_index,
                    log_index = %log.log_index,
                    removed = log.removed,
                    "skipping log excluded by the indexer or its contract handler"
                );
                if let Err(error) = db.set_log_processed(log).await {
                    error!(block_id, %error, "failed to mark skipped log as processed");
                    panic!("failed to mark skipped log as processed")
                }
                continue;
            }

            logs_to_process.push(log);
        }

        if logs_handler.supports_atomic_batches() && !logs_to_process.is_empty() {
            // Only the whole-block batch may release the lock while it waits: nothing of this block
            // is visible yet. A reorg correction, or the per-log fallback below, leaves committed
            // state behind, so those keep it held.
            match collect_log_batch(
                logs_handler,
                &logs_to_process,
                is_synced,
                &prefetched,
                indexer_state,
                &mut processing_lock,
                !reorg_corrected,
            )
            .await
            {
                Ok(()) => {
                    let marked = retry_with_backoff(MARK_PROCESSED_ATTEMPTS, MARK_PROCESSED_INITIAL_BACKOFF, || {
                        db.set_log_batch_processed(logs_to_process.clone())
                    })
                    .await;

                    if let Err(error) = marked {
                        error!(block_id, %error, "failed to mark batched logs as processed, panicking to prevent data loss");
                        panic!("failed to mark batched logs as processed, panicking to prevent data loss")
                    }
                }
                // Verification failed while the batch waited: the index is halted and must be
                // rebuilt, so stop before marking, publishing or advancing anything. The caller's
                // halt path parks the indexer.
                Err(CoreEthereumIndexerError::VerificationHalted) => return None,
                // Only a failure raised by the batch itself is known to have rolled back. Every
                // other error can equally come from the commit, where the batch's effects may
                // already be durable and its events already published: replaying the logs would
                // then apply and publish them a second time, which accumulating state such as the
                // Safe rejection aggregates cannot absorb.
                Err(CoreEthereumIndexerError::ProcessError(error)) => {
                    error!(block_id, %error, "failed to process batched logs, retrying individually");

                    // Each log is replayed as an atomic batch of its own, handed the block's
                    // pre-fetched chain data: it is keyed by transaction hash and by Safe discovery
                    // block, so it holds exactly what the replayed log would otherwise fetch again.
                    for log in logs_to_process {
                        match collect_log_batch(
                            logs_handler,
                            from_ref(&log),
                            is_synced,
                            &prefetched,
                            indexer_state,
                            &mut processing_lock,
                            false,
                        )
                        .await
                        {
                            Ok(()) => match db.set_log_processed(log).await {
                                Ok(_) => {}
                                Err(error) => {
                                    error!(block_id, %error, "failed to mark log as processed, panicking to prevent data loss");
                                    panic!("failed to mark log as processed, panicking to prevent data loss")
                                }
                            },
                            // Verification failed while this log waited: stop the fallback without
                            // marking it or any later log, and let the caller's halt path park.
                            Err(CoreEthereumIndexerError::VerificationHalted) => return None,
                            Err(CoreEthereumIndexerError::ProcessError(error)) => {
                                error!(block_id, %error, "failed to process log, continuing indexing");
                            }
                            Err(error) => {
                                error!(block_id, %error, "failed to process log, panicking to prevent data loss");
                                panic!("failed to process log, panicking to prevent data loss")
                            }
                        }
                    }
                }
                Err(error) => {
                    error!(
                        block_id,
                        %error,
                        "batched logs failed with an outcome that is not known to have rolled back, \
                         panicking to prevent duplicate state"
                    );
                    panic!(
                        "batched logs failed with an unknown transaction outcome, panicking to prevent duplicate state"
                    )
                }
            }
        } else {
            for log in logs_to_process {
                match logs_handler.collect_log_event(log.clone(), is_synced).await {
                    Ok(()) => match db.set_log_processed(log).await {
                        Ok(_) => {}
                        Err(error) => {
                            error!(block_id, %error, "failed to mark log as processed, panicking to prevent data loss");
                            panic!("failed to mark log as processed, panicking to prevent data loss")
                        }
                    },
                    Err(CoreEthereumIndexerError::ProcessError(error)) => {
                        error!(block_id, %error, "failed to process log, continuing indexing");
                    }
                    Err(error) => {
                        error!(block_id, %error, "failed to process log, panicking to prevent data loss");
                        panic!("failed to process log, panicking to prevent data loss")
                    }
                }
            }
        }

        // if we made it this far, no errors occurred and we can update checksums and indexer state
        if !finalize_block {
            #[cfg(all(feature = "telemetry", not(test)))]
            if let Some(metric) = METRIC_INDEXER_CURRENT_BLOCK.as_ref() {
                metric.set(block_id as f64);
            }

            debug!(
                block_id,
                "processed block logs without finalizing checksum or indexer state"
            );
            return Some(());
        }

        match db.update_logs_checksums().await {
            Ok(last_log_checksum) => {
                let checksum = if fetch_checksum_from_db {
                    let last_log = block.logs.into_iter().next_back()?;
                    let log = db.get_log(block_id, last_log.tx_index, last_log.log_index).await.ok()?;

                    log.checksum?
                } else {
                    last_log_checksum.to_string()
                };

                if log_count != 0 {
                    info!(
                        block_number = block_id,
                        log_count, last_log_checksum = ?checksum, "Indexer state update",
                    );

                    #[cfg(all(feature = "telemetry", not(test)))]
                    {
                        if let Ok(checksum_hash) = Hash::from_hex(checksum.as_str()) {
                            if let Some(metric) = METRIC_INDEXER_CHECKSUM.as_ref() {
                                metric.set(checksum_low_32_bits(&checksum_hash).into());
                            }
                        } else {
                            error!("Invalid checksum generated from logs");
                        }
                    }
                }
                let marked =
                    retry_with_backoff(MARK_INDEXED_BLOCK_ATTEMPTS, MARK_INDEXED_BLOCK_INITIAL_BACKOFF, || {
                        db.set_indexer_state_info(None, block_id_u32)
                    })
                    .await;
                match marked {
                    Ok(_) => {
                        #[cfg(all(feature = "telemetry", not(test)))]
                        if let Some(metric) = METRIC_INDEXER_CURRENT_BLOCK.as_ref() {
                            metric.set(block_id as f64);
                        }
                        trace!(block_id, "updated indexer state info");
                    }
                    Err(error) => {
                        indexer_state.mark_indexed_block_update_failed();
                        error!(block_id, %error, "failed to update indexer state info");
                    }
                }
            }
            Err(error) => {
                error!(block_id, %error, "failed to update checksums for logs from block");
                panic!("Critical: Failed to save indexer state. Cannot continue without persisting checksums.");
            }
        }

        debug!(block_id, "processed block logs - events published via IndexerState",);

        Some(())
    }

    /// Detects blockchain reorganization by checking for removed logs in a block.
    ///
    /// This function scans logs in a block to identify if any have been marked as removed
    /// (indicating they were part of a reorganized chain). When a reorg is detected,
    /// it returns information about which blocks and channels are affected.
    ///
    /// # Arguments
    ///
    /// * `block` - The block with logs to check for reorg indicators
    ///
    /// # Returns
    ///
    /// * `Option<ReorgInfo>` - Information about the detected reorg, or None if no reorg was detected
    fn detect_reorg(block: &BlockWithLogs) -> Option<ReorgInfo> {
        let removed_logs: Vec<&SerializableLog> = block.logs.iter().filter(|log| log.removed).collect();

        if removed_logs.is_empty() {
            return None;
        }

        let affected_blocks: Vec<u64> = removed_logs.iter().map(|log| log.block_number).collect();
        let min_block = affected_blocks.iter().min().copied().unwrap_or(block.block_id);
        let max_block = affected_blocks.iter().max().copied().unwrap_or(block.block_id);

        Some(ReorgInfo {
            detected_at_block: block.block_id,
            affected_block_range: (min_block, max_block),
            removed_log_count: removed_logs.len(),
        })
    }

    /// Handle blockchain reorganization by inserting corrective states
    ///
    /// When a blockchain reorg occurs, this function preserves the audit trail by inserting
    /// **corrective states** that restore affected channels to their pre-reorg state, without
    /// deleting any historical data.
    ///
    /// # Algorithm
    ///
    /// 1. **Identify affected channels**: Query all channel states in the affected block range
    /// 2. **Find last valid state**: For each affected channel, locate the most recent state before the reorg occurred
    ///    (the "watermark" state)
    /// 3. **Insert corrective state**: Create a new state at synthetic position `(canonical_block, 0, 0)` with the
    ///    watermark state's values and `reorg_correction = true`
    /// 4. **Skip channels without prior state**: Channels opened during the reorg are skipped (they will be re-indexed
    ///    with the canonical chain)
    ///
    /// # Corrective States
    ///
    /// Corrective states are special state records that:
    /// - Are inserted at **synthetic positions** `(canonical_block, 0, 0)` where `canonical_block` is the first valid
    ///   block after the reorg
    /// - Have the `reorg_correction` flag set to `true` to distinguish them from normal states
    /// - Contain the same state values (balance, status, etc.) as the last valid state before the reorg
    /// - Preserve the complete audit trail - no data is ever deleted
    ///
    /// The synthetic position `(block, 0, 0)` ensures corrective states are ordered before any
    /// real events at the same block (which have `tx_index > 0` or `log_index > 0`).
    ///
    /// # Audit Trail Preservation
    ///
    /// This function follows the **never-delete principle**:
    /// - Invalidated states from reorganized blocks remain in the database
    /// - Temporal queries automatically use corrective states to reflect canonical chain state
    /// - Complete history is preserved for auditing and forensic analysis
    /// - Multiple reorgs can occur - each adds new corrective states without removing old ones
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection implementing required operations
    /// * `reorg_info` - Information about the detected reorganization:
    ///   - `affected_block_range`: `(min_block, max_block)` range that was reorganized
    ///   - `removed_log_count`: Number of logs removed during the reorg (for metrics)
    /// * `canonical_block` - The first valid block number on the canonical chain after the reorg. This is where
    ///   corrective states are positioned.
    ///
    /// # Returns
    ///
    /// Returns `Ok(count)` where `count` is the number of channels that received corrective states.
    ///
    /// A count of 0 indicates either:
    /// - No channels were affected by the reorg
    /// - All affected channels were opened during the reorg (no prior state to restore)
    ///
    /// # Errors
    ///
    /// Returns `CoreEthereumIndexerError::ProcessError` if:
    /// - Database queries fail while identifying affected channels
    /// - Cannot query for last valid states before the reorg
    /// - Inserting corrective states into the database fails
    ///
    /// On error, the function may have partially completed. Some channels may have received
    /// corrective states while others have not. The indexer should be restarted to retry.
    ///
    /// # Edge Cases
    ///
    /// - **Channels opened during reorg**: Skipped (no prior state to restore)
    /// - **Multiple states at same block**: Uses lexicographic ordering to find the correct watermark
    /// - **Reorg at block boundaries**: Correctly handles inclusive/exclusive range logic
    /// - **Repeated reorgs**: Each creates new corrective states; all history is preserved
    /// - **Large reorgs**: Efficiently processes 100+ affected blocks with minimal overhead
    ///
    /// # Performance
    ///
    /// - Scales linearly with the number of affected channels, not the number of blocks
    /// - Uses database indices for efficient state lookups
    /// - Tested with reorgs affecting 50+ channels and 100+ blocks
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Reorg detected: blocks 1100-1200 were reorganized
    /// let reorg_info = ReorgInfo {
    ///     detected_at_block: 1250,
    ///     affected_block_range: (1100, 1200),
    ///     removed_log_count: 73,
    /// };
    ///
    /// // Canonical chain resumes at block 1201
    /// let corrected = handle_reorg(&db, &reorg_info, 1201).await?;
    ///
    /// // corrected = number of channels that received corrective states
    /// info!(corrected, "Reorg handling complete");
    /// ```
    ///
    /// # See Also
    ///
    /// - [`ReorgInfo`] - Structure containing reorg detection information
    /// - Design document section 6.5 - Detailed reorg handling specification
    async fn handle_reorg(
        logs_handler: &U,
        db: &Db,
        reorg_info: &ReorgInfo,
        canonical_block: u64,
        indexer_state: &IndexerState,
    ) -> Result<usize>
    where
        Db: BlokliDbGeneralModelOperations
            + BlokliDbInfoOperations
            + BlokliDbLogOperations
            + Clone
            + Send
            + Sync
            + 'static,
    {
        let (min_block, max_block) = reorg_info.affected_block_range;
        let db_conn = db.conn(TargetDb::Index);

        info!(
            min_block,
            max_block, canonical_block, "Processing reorg: identifying affected channels"
        );

        // Subscribers must stop before canonical history and cursor anchors are changed.
        if !indexer_state.signal_shutdown() {
            error!("Failed to signal shutdown to subscriptions after reorg - channel may be closed");
        } else {
            info!("Signaled shutdown to active subscriptions after reorg");
        }

        logs_handler.revert_block_derived_state(min_block).await?;

        // Step 1: Query channel_state table for all states in the affected block range
        // This tells us which channels were affected by the reorg
        let affected_states = ChannelState::find()
            .filter(
                Condition::all()
                    .add(channel_state::Column::PublishedBlock.gte(min_block))
                    .add(channel_state::Column::PublishedBlock.lte(max_block)),
            )
            .all(db_conn)
            .await
            .map_err(|e| {
                CoreEthereumIndexerError::ProcessError(format!("Failed to query affected channel states: {}", e))
            })?;

        // Extract unique channel IDs
        let affected_channel_ids: HashSet<i64> = affected_states.iter().map(|state| state.channel_id).collect();

        info!(affected_count = affected_channel_ids.len(), "Found affected channels");

        let mut corrected_count = 0;

        // Step 2: For each affected channel, find the last valid state before the reorg
        for channel_id in affected_channel_ids {
            // Query for the last state before the minimum affected block
            let last_valid_state = ChannelState::find()
                .filter(channel_state::Column::ChannelId.eq(channel_id))
                .filter(channel_state::Column::PublishedBlock.lt(min_block))
                .order_by_desc(channel_state::Column::PublishedBlock)
                .order_by_desc(channel_state::Column::PublishedTxIndex)
                .order_by_desc(channel_state::Column::PublishedLogIndex)
                .one(db_conn)
                .await
                .map_err(|e| {
                    CoreEthereumIndexerError::ProcessError(format!(
                        "Failed to query last valid state for channel {}: {}",
                        channel_id, e
                    ))
                })?;

            // If no prior state exists, the channel was opened during the reorg
            // In this case, no correction is needed - the channel will be re-indexed
            let Some(valid_state) = last_valid_state else {
                debug!(channel_id, "Channel was opened during reorg, skipping correction");
                continue;
            };

            // Step 3: Insert corrective state at synthetic position (canonical_block, 0, 0)
            // This state represents the canonical state after reorg recovery
            let canonical_block = u64_to_i64(canonical_block, "canonical_block")?;
            let corrective_state = channel_state::ActiveModel {
                id: Default::default(), // Auto-increment
                channel_id: Set(channel_id),
                balance: Set(valid_state.balance),
                status: Set(valid_state.status),
                epoch: Set(valid_state.epoch),
                ticket_index: Set(valid_state.ticket_index),
                closure_time: Set(valid_state.closure_time),
                corrupted_state: Set(valid_state.corrupted_state),
                published_block: Set(canonical_block),
                published_tx_index: Set(0),  // Synthetic position
                published_log_index: Set(0), // Synthetic position
                reorg_correction: Set(true), // Mark as reorg correction
            };

            corrective_state.insert(db_conn).await.map_err(|e| {
                CoreEthereumIndexerError::ProcessError(format!(
                    "Failed to insert corrective state for channel {}: {}",
                    channel_id, e
                ))
            })?;

            corrected_count += 1;

            debug!(channel_id, canonical_block, "Inserted corrective state");
        }

        info!(corrected_count, "Reorg handling complete");

        Ok(corrected_count)
    }

    async fn update_chain_head(rpc: &T, chain_head: Arc<AtomicU64>) -> u64
    where
        T: HoprIndexerRpcOperations + 'static,
    {
        match rpc.block_number().await {
            Ok(head) => {
                chain_head.store(head, Ordering::Relaxed);
                debug!(head, "Updated chain head");
                head
            }
            Err(error) => {
                error!(%error, "Failed to fetch block number from RPC");
                panic!("Failed to fetch block number from RPC, cannot continue indexing due to {error}")
            }
        }
    }

    /// Checks if the logs database has any existing data.
    ///
    /// This method determines whether the database already contains logs, which helps
    /// decide whether to download a snapshot for faster synchronization. It queries
    /// the database for the total log count and returns an error if the query fails
    /// (e.g., when the database doesn't exist yet).
    ///
    /// # Returns
    ///
    /// - `Ok(true)` if the database contains one or more logs
    /// - `Ok(false)` if the database is empty
    /// - `Err(e)` if the database cannot be queried
    async fn has_logs_data(&self) -> Result<bool> {
        self.db
            .get_logs_count(None, None)
            .await
            .map(|count| count > 0)
            .map_err(|e| CoreEthereumIndexerError::SnapshotError(e.to_string()))
    }

    /// Downloads and installs a database snapshot for faster initial synchronization.
    ///
    /// This method coordinates the snapshot download process by:
    /// 1. Validating the indexer configuration
    /// 2. Creating a snapshot manager instance
    /// 3. Downloading and extracting the snapshot to the data directory
    ///
    /// Snapshots allow new nodes to quickly synchronize with the network by downloading
    /// pre-built database files instead of fetching all historical logs from scratch.
    ///
    /// # Returns
    ///
    /// - `Ok(SnapshotInfo)` containing details about the downloaded snapshot
    /// - `Err(CoreEthereumIndexerError::SnapshotError)` if validation or download fails
    ///
    /// # Prerequisites
    ///
    /// - Configuration must be valid (proper URL format, data directory set)
    /// - Sufficient disk space must be available
    /// - Network connectivity to the snapshot URL
    pub async fn download_snapshot(&self) -> Result<SnapshotInfo> {
        // Validate config before proceeding
        if let Err(e) = self.cfg.validate() {
            return Err(CoreEthereumIndexerError::SnapshotError(e.to_string()));
        }

        let snapshot_manager = SnapshotManager::with_db(self.db.clone())
            .map_err(|e| CoreEthereumIndexerError::SnapshotError(e.to_string()))?;

        let data_dir = Path::new(&self.cfg.data_directory);

        // The URL and digest have been verified so we can just use them.
        let Some(url) = &self.cfg.logs_snapshot_url else {
            return Err(CoreEthereumIndexerError::SnapshotError(
                "Logs snapshot URL is not configured".to_string(),
            ));
        };
        let Some(expected_sha256) = &self.cfg.logs_snapshot_sha256 else {
            return Err(CoreEthereumIndexerError::SnapshotError(
                "Logs snapshot SHA-256 is not configured".to_string(),
            ));
        };

        snapshot_manager
            .download_and_setup_snapshot(url, expected_sha256, data_dir)
            .await
            .map_err(|e| CoreEthereumIndexerError::SnapshotError(e.to_string()))
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]
mod tests {
    use std::{
        collections::BTreeSet,
        pin::Pin,
        sync::{
            Arc, Mutex as StdMutex,
            atomic::{AtomicBool as StdAtomicBool, AtomicUsize as StdAtomicUsize, Ordering as StdOrdering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use blokli_chain_rpc::{BlockWithLogs, SafeOwnersSnapshot, errors::RpcError, tip::ChainTip};
    use blokli_chain_types::{ContractAddresses, chain_events::ChainEventType};
    use blokli_db::{
        TargetDb, accounts::BlokliDbAccountOperations, db::BlokliDb, errors::DbSqlError,
        safe_contracts::BlokliDbSafeContractOperations, safe_history::BlokliDbSafeHistoryOperations,
    };
    use blokli_db_entity::{
        account, chain_info, channel,
        prelude::{Account, Channel},
    };
    use futures::{FutureExt, Stream, channel::mpsc::unbounded, join};
    use hex_literal::hex;
    use hopr_bindings::{
        exports::alloy::{
            dyn_abi::DynSolValue,
            primitives::{Address as AlloyAddress, B256},
            rpc::json_rpc::ErrorPayload,
            transports::{RpcError as AlloyRpcError, TransportErrorKind},
        },
        hopr_token::HoprToken::{Approval, Transfer},
    };
    use hopr_types::{
        crypto::{
            keypairs::{Keypair, OffchainKeypair},
            prelude::ChainKeypair,
        },
        internal::account::{AccountEntry, AccountType},
        primitive::prelude::*,
    };
    use mockall::{mock, predicate};
    use multiaddr::Multiaddr;
    use tokio::sync::{Notify, watch};

    use super::*;
    use crate::{
        safe_owner_refresh::SAFE_SNAPSHOT_BATCH_SIZE,
        traits::{ChainLogHandler, MockChainLogHandler, PrefetchedTransactions},
        verification::compare_logs,
    };

    lazy_static::lazy_static! {
        static ref ALICE_OKP: OffchainKeypair = OffchainKeypair::random();
        static ref ALICE_KP: ChainKeypair = ChainKeypair::from_secret(&hex!("492057cf93e99b31d2a85bc5e98a9c3aa0021feec52c227cc8170e8f7d047775")).expect("lazy static keypair should be constructible");
        static ref ALICE: Address = ALICE_KP.public().to_address();
        static ref BOB_OKP: OffchainKeypair = OffchainKeypair::random();
        static ref BOB: Address = hex!("3798fa65d6326d3813a0d33489ac35377f4496ef").into();
        static ref CHRIS: Address = hex!("250eefb2586ab0873befe90b905126810960ee7c").into();

        static ref RANDOM_ANNOUNCEMENT_CHAIN_EVENT: ChainEventType = ChainEventType::Announcement {
            peer: (*OffchainKeypair::from_secret(&hex!("14d2d952715a51aadbd4cc6bfac9aa9927182040da7b336d37d5bb7247aa7566")).expect("lazy static keypair should be constructible").public()).into(),
            address: hex!("2f4b7662a192b8125bbf51cfbf1bf5cc00b2c8e5").into(),
            multiaddresses: vec![Multiaddr::empty()],
        };
    }

    #[test]
    fn test_checksum_low_32_bits_uses_last_four_bytes() {
        let checksum_hash = Hash::from_hex("0x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20")
            .expect("valid checksum hash");

        assert_eq!(checksum_low_32_bits(&checksum_hash), 0x1d1e1f20);
    }

    fn build_announcement_logs(
        address: Address,
        size: usize,
        block_number: u64,
        starting_log_index: u64,
    ) -> anyhow::Result<Vec<SerializableLog>> {
        let mut logs: Vec<SerializableLog> = vec![];
        let block_hash = Hash::create(&[format!("my block hash {block_number}").as_bytes()]);

        for i in 0..size {
            let test_multiaddr: Multiaddr = format!("/ip4/1.2.3.4/tcp/{}", 1000 + i).parse()?;
            let tx_index = u64::try_from(i)?;
            let log_index: u64 = starting_log_index + tx_index;

            logs.push(SerializableLog {
                address,
                block_hash: block_hash.into(),
                topics: vec![hopr_bindings::hopr_announcements_events::HoprAnnouncementsEvents::AddressAnnouncement::SIGNATURE_HASH.into()],
                data: DynSolValue::Tuple(vec![
                    DynSolValue::Address(AlloyAddress::from_hopr_address(address)),
                    DynSolValue::String(test_multiaddr.to_string()),
                ])
                .abi_encode(),
                tx_hash: Hash::create(&[format!("my tx hash {i}").as_bytes()]).into(),
                tx_index,
                block_number,
                log_index,
                ..Default::default()
            });
        }

        Ok(logs)
    }

    mock! {
        HoprIndexerOps {}     // Name of the mock struct, less the "Mock" prefix

        #[async_trait]
        impl HoprIndexerRpcOperations for HoprIndexerOps {
            async fn block_number(&self) -> blokli_chain_rpc::errors::Result<u64>;
            async fn block_hash(&self, block: u64) -> blokli_chain_rpc::errors::Result<Option<hopr_types::crypto::types::Hash>>;
            fn cached_confirmed_block(&self) -> Option<u64>;
            fn cached_header_timestamp(&self, block: u64) -> Option<u64>;
            async fn get_transaction_sender(&self, tx_hash: hopr_types::crypto::types::Hash) -> blokli_chain_rpc::errors::Result<Address>;
            async fn get_transaction_bytes(&self, tx_hash: hopr_types::crypto::types::Hash) -> blokli_chain_rpc::errors::Result<Vec<u8>>;
            async fn get_transaction_bytes_batch(&self, tx_hashes: &[hopr_types::crypto::types::Hash]) -> Vec<blokli_chain_rpc::errors::Result<Vec<u8>>>;

            fn try_stream_logs<'a>(
                &'a self,
                start_block_number: u64,
                filters: FilterSet,
                is_synced: bool,
            ) -> blokli_chain_rpc::errors::Result<Pin<Box<dyn Stream<Item = BlockWithLogs> + Send + 'a>>>;

            async fn get_logs_for_address(
                &self,
                address: Address,
                topics: Vec<B256>,
                from_block: u64,
                to_block: u64,
            ) -> blokli_chain_rpc::errors::Result<Vec<blokli_chain_rpc::Log>>;

            async fn get_safe_owners_and_threshold(&self, safe_address: Address, block: u64) -> blokli_chain_rpc::errors::Result<blokli_chain_rpc::SafeOwnersSnapshot>;
            async fn get_safe_owners_and_thresholds(&self, safe_addresses: Vec<Address>, block: u64) -> blokli_chain_rpc::errors::Result<Vec<blokli_chain_rpc::errors::Result<blokli_chain_rpc::SafeOwnersSnapshot>>>;
            async fn get_xdai_balance(&self, address: Address) -> blokli_chain_rpc::errors::Result<XDaiBalance>;
            async fn get_hopr_balance(&self, address: Address) -> blokli_chain_rpc::errors::Result<HoprBalance>;
            async fn get_xhopr_balance(&self, address: Address) -> blokli_chain_rpc::errors::Result<XHoprBalance>;
            async fn get_hopr_allowance(&self, owner: Address, spender: Address) -> blokli_chain_rpc::errors::Result<HoprBalance>;
            async fn get_transaction_count(&self, address: Address) -> blokli_chain_rpc::errors::Result<u64>;
            async fn get_channel_closure_notice_period(&self) -> blokli_chain_rpc::errors::Result<std::time::Duration>;
            async fn get_hopr_module_from_safe(&self, safe_address: Address) -> blokli_chain_rpc::errors::Result<Option<Address>>;

            fn subscribe_tip(&self) -> Option<watch::Receiver<Option<ChainTip>>>;
            async fn get_logs_for_block_range(
                &self,
                filters: Vec<Filter>,
                from_block: u64,
                to_block: u64,
            ) -> blokli_chain_rpc::errors::Result<Vec<SerializableLog>>;
        }
    }

    /// Returns mock RPC operations without a chain tip, so post-finality verification stays off.
    fn mock_rpc() -> MockHoprIndexerOps {
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_subscribe_tip().returning(|| None);
        rpc.expect_cached_confirmed_block().return_const(None);
        rpc
    }

    /// Time that a test gives the indexer to take one more step after the halt check.
    ///
    /// Each test first waits for a mocked call that runs before the check. Thus this period elapses
    /// without progress only when the indexer is parked.
    const HALT_QUIET_PERIOD: Duration = Duration::from_millis(500);

    /// Asserts that the indexer does not take one more step after its halt check.
    async fn assert_halts_without_progress<F>(progress: F, what: &str)
    where
        F: Future<Output = ()>,
    {
        assert!(
            tokio::time::timeout(HALT_QUIET_PERIOD, progress).await.is_err(),
            "{what}"
        );
    }

    /// Upper bound for a setup step of a halt test.
    const HALT_SETUP_TIMEOUT: Duration = Duration::from_secs(5);

    /// Waits for a setup signal of a halt test and fails when the signal does not arrive in time.
    async fn wait_for_setup(signal: &Notify, what: &str) {
        assert!(
            tokio::time::timeout(HALT_SETUP_TIMEOUT, signal.notified())
                .await
                .is_ok(),
            "{what}"
        );
    }

    #[derive(Clone)]
    struct SafeRefreshHandler {
        contract_addresses: Arc<ContractAddresses>,
        db: BlokliDb,
        indexer_state: IndexerState,
        primary_topic: B256,
        safe_address: Address,
        safe_created: Arc<StdAtomicBool>,
    }

    #[async_trait]
    impl ChainLogHandler for SafeRefreshHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            vec![self.contract_addresses.announcements]
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            self.contract_addresses.clone()
        }

        fn contract_address_topics(&self, contract: Address) -> Vec<B256> {
            if contract == self.contract_addresses.announcements {
                vec![self.primary_topic]
            } else {
                Vec::new()
            }
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            if !self.safe_created.swap(true, StdOrdering::SeqCst) {
                self.db
                    .create_safe_contract(None, self.safe_address, Address::default(), self.safe_address, 1, 0, 0)
                    .await
                    .map_err(CoreEthereumIndexerError::from)?;
                self.indexer_state.mark_safe_filters_dirty();
            }

            Ok(())
        }
    }

    #[derive(Clone)]
    struct ApprovalFilterHandler {
        contract_addresses: Arc<ContractAddresses>,
        primary_topic: B256,
    }

    #[async_trait]
    impl ChainLogHandler for ApprovalFilterHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            vec![self.contract_addresses.announcements, self.contract_addresses.token]
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            self.contract_addresses.clone()
        }

        fn contract_address_topics(&self, contract: Address) -> Vec<B256> {
            if contract == self.contract_addresses.announcements {
                vec![self.primary_topic]
            } else {
                Vec::new()
            }
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn continuous_filters_only_request_channels_approvals_of_tracked_safes() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let announcement_address = Address::from([0x11; 20]);
        let token_address = Address::from([0x22; 20]);
        let safe_address = Address::from([0x33; 20]);
        let other_address = Address::from([0x44; 20]);
        let channels_address = Address::from([0x66; 20]);
        let primary_topic = B256::repeat_byte(0x55);
        let contract_addresses = Arc::new(ContractAddresses {
            announcements: announcement_address,
            token: token_address,
            channels: channels_address,
            ..ContractAddresses::default()
        });
        let handler = ApprovalFilterHandler {
            contract_addresses,
            primary_topic,
        };

        db.create_safe_contract(None, safe_address, Address::default(), safe_address, 1, 0, 0)
            .await?;

        let filters = Indexer::<MockHoprIndexerOps, ApprovalFilterHandler, BlokliDb>::generate_log_filters(
            &db,
            &handler,
            LogFilterPhase::Continuous,
        )
        .await?;

        assert_eq!(filters.token.len(), 1);
        assert!(
            filters
                .no_token
                .iter()
                .any(|filter| filter.matches_address(AlloyAddress::from_hopr_address(safe_address)))
        );
        let approval_filter = &filters.token[0];
        let word = |address: Address| AlloyAddress::from_hopr_address(address).into_word();
        assert!(approval_filter.matches_address(AlloyAddress::from_hopr_address(token_address)));
        assert!(approval_filter.matches_topics(&[
            Approval::SIGNATURE_HASH,
            word(safe_address),
            word(channels_address),
        ]));
        // Another owner, another spender or another event is not requested.
        assert!(!approval_filter.matches_topics(&[
            Approval::SIGNATURE_HASH,
            word(other_address),
            word(channels_address),
        ]));
        assert!(!approval_filter.matches_topics(&[Approval::SIGNATURE_HASH, word(safe_address), word(other_address),]));
        assert!(!approval_filter.matches_topics(&[
            Transfer::SIGNATURE_HASH,
            word(safe_address),
            word(channels_address),
        ]));
        assert_eq!(
            filters
                .all
                .iter()
                .filter(|filter| filter.matches_address(AlloyAddress::from_hopr_address(token_address)))
                .count(),
            1
        );

        Ok(())
    }

    #[tokio::test]
    async fn historical_filters_never_request_safe_owner_events() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let safe_address = Address::from([0x33; 20]);
        let contract_addresses = Arc::new(ContractAddresses {
            announcements: Address::from([0x11; 20]),
            token: Address::from([0x22; 20]),
            ..ContractAddresses::default()
        });
        let handler = ApprovalFilterHandler {
            contract_addresses,
            primary_topic: B256::repeat_byte(0x55),
        };

        db.create_safe_contract(None, safe_address, Address::default(), safe_address, 1, 0, 0)
            .await?;

        let filters = Indexer::<MockHoprIndexerOps, ApprovalFilterHandler, BlokliDb>::generate_log_filters(
            &db,
            &handler,
            LogFilterPhase::HistoricalDiscovery,
        )
        .await?;

        let safe_topics = crate::constants::topics::safe_contract();
        for filter in filters.all.iter().chain(filters.no_token.iter()) {
            assert!(!filter.matches_address(AlloyAddress::from_hopr_address(safe_address)));
            for topic in &safe_topics {
                assert!(!filter.matches_topics(&[*topic]));
            }
        }

        // The continuous phase does request them for the tracked Safe.
        let live = Indexer::<MockHoprIndexerOps, ApprovalFilterHandler, BlokliDb>::generate_log_filters(
            &db,
            &handler,
            LogFilterPhase::Continuous,
        )
        .await?;
        assert!(
            live.all
                .iter()
                .any(|filter| filter.matches_address(AlloyAddress::from_hopr_address(safe_address)))
        );

        Ok(())
    }

    fn snapshot_of(owner: Address, threshold: u64) -> SafeOwnersSnapshot {
        SafeOwnersSnapshot {
            owners: vec![owner],
            threshold,
        }
    }

    fn fast_timings() -> RefreshTimings {
        RefreshTimings {
            retry_min: Duration::from_millis(5),
            retry_max: Duration::from_millis(20),
            long_tail_after: 100,
            long_tail: Duration::from_secs(60),
        }
    }

    /// A running refresh task with the channel to the (test-driven) indexing loop.
    struct RefreshHarness {
        state: IndexerState,
        latest: Arc<AtomicU64>,
        results: futures::channel::mpsc::Receiver<SafeSnapshotRead>,
        _task: AbortOnDrop,
    }

    fn start_refresh(rpc: MockHoprIndexerOps, latest_block: u64, timings: RefreshTimings) -> RefreshHarness {
        let state = IndexerState::default();
        let latest = Arc::new(AtomicU64::new(latest_block));
        let (tx, results) = channel::<SafeSnapshotRead>(SAFE_SNAPSHOT_CONCURRENCY * 2);
        let task = tokio::spawn(supervise_safe_owner_refresh(
            Arc::new(rpc),
            state.clone(),
            latest.clone(),
            tx,
            timings,
        ));
        RefreshHarness {
            state,
            latest,
            results,
            _task: AbortOnDrop(task),
        }
    }

    impl RefreshHarness {
        /// Stores `count` results like the indexing loop does.
        async fn store(&mut self, db: &BlokliDb, count: usize) {
            for _ in 0..count {
                let read = tokio::time::timeout(Duration::from_secs(10), self.results.next())
                    .await
                    .expect("refresh result in time")
                    .expect("refresh task alive");
                store_safe_owner_snapshot(db, &self.state, read).await;
            }
        }
    }

    #[tokio::test]
    async fn safe_owner_refresh_stores_the_chain_state_for_reported_safes() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let (safe_one, safe_two) = (Address::from([0x31; 20]), Address::from([0x32; 20]));
        let (stale_owner, current_owner) = (Address::from([0x41; 20]), Address::from([0x42; 20]));
        for safe in [safe_one, safe_two] {
            db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
                .await?;
        }
        // State left over from a previous run: the owner was replaced while the indexer was down.
        db.apply_safe_owner_snapshot(None, safe_one, vec![stale_owner], "1".into(), 100)
            .await?;

        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds()
            .withf(|safes, block| safes.len() == 2 && *block == 200)
            .times(1)
            .returning(move |safes, _| Ok(safes.iter().map(|_| Ok(snapshot_of(current_owner, 2))).collect()));
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        // The indexing loop lists the pending Safes (only those below the block) and reports them.
        for safe in db.get_safes_pending_owner_snapshot(None, 200).await? {
            refresh.state.mark_safe_owner_snapshot_pending(safe);
        }
        refresh.store(&db, 2).await;

        for safe in [safe_one, safe_two] {
            assert_eq!(db.get_safe_owners(None, safe).await?, vec![current_owner]);
            assert_eq!(db.get_safe_threshold(None, safe).await?.as_deref(), Some("2"));
            assert_eq!(db.get_safe_owners_synced_block(None, safe).await?, Some(200));
        }
        // Resumable: nothing is pending at that block any more, so a restart reads nothing.
        assert!(db.get_safes_pending_owner_snapshot(None, 200).await?.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn safe_owner_refresh_splits_safes_into_bounded_batches() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let total = SAFE_SNAPSHOT_BATCH_SIZE * 2 + 5;
        for i in 0..total {
            let mut bytes = [0x50_u8; 20];
            bytes[..8].copy_from_slice(&(i as u64).to_be_bytes());
            db.create_safe_contract(
                None,
                Address::from(bytes),
                Address::default(),
                Address::from(bytes),
                1,
                0,
                0,
            )
            .await?;
        }

        let sizes = Arc::new(StdMutex::new(Vec::new()));
        let recorded = sizes.clone();
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds().returning(move |safes, _| {
            recorded.lock().expect("lock").push(safes.len());
            Ok(safes
                .iter()
                .map(|_| Ok(snapshot_of(Address::from([0x42; 20]), 1)))
                .collect())
        });
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        for safe in db.get_safes_pending_owner_snapshot(None, 200).await? {
            refresh.state.mark_safe_owner_snapshot_pending(safe);
        }
        refresh.store(&db, total).await;

        let mut sizes = sizes.lock().expect("lock").clone();
        sizes.sort_unstable();
        assert_eq!(sizes, vec![5, SAFE_SNAPSHOT_BATCH_SIZE, SAFE_SNAPSHOT_BATCH_SIZE]);
        assert!(db.get_safes_pending_owner_snapshot(None, 200).await?.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn safe_owner_refresh_retries_only_the_failed_safes() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let (flaky, healthy) = (Address::from([0x33; 20]), Address::from([0x34; 20]));
        let owner = Address::from([0x43; 20]);
        for safe in [flaky, healthy] {
            db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
                .await?;
        }

        let healthy_reads = Arc::new(StdAtomicUsize::new(0));
        let flaky_reads = Arc::new(StdAtomicUsize::new(0));
        let (healthy_counter, flaky_counter) = (healthy_reads.clone(), flaky_reads.clone());
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds().returning(move |safes, _| {
            Ok(safes
                .iter()
                .map(|safe| {
                    if *safe == flaky && flaky_counter.fetch_add(1, StdOrdering::SeqCst) < 2 {
                        Err(RpcError::MulticallFailure(0, "reverted".into()))
                    } else {
                        if *safe != flaky {
                            healthy_counter.fetch_add(1, StdOrdering::SeqCst);
                        }
                        Ok(snapshot_of(owner, 1))
                    }
                })
                .collect())
        });
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        refresh.state.mark_safe_owner_snapshot_pending(flaky);
        refresh.state.mark_safe_owner_snapshot_pending(healthy);
        refresh.store(&db, 2).await;

        assert_eq!(flaky_reads.load(StdOrdering::SeqCst), 3, "two failures, then success");
        assert_eq!(
            healthy_reads.load(StdOrdering::SeqCst),
            1,
            "a stored Safe is not read again"
        );
        for safe in [flaky, healthy] {
            assert_eq!(db.get_safe_owners(None, safe).await?, vec![owner]);
        }

        Ok(())
    }

    #[tokio::test]
    async fn safe_owner_refresh_isolates_safes_that_failed_in_a_batch() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let safes = [
            Address::from([0x61; 20]),
            Address::from([0x62; 20]),
            Address::from([0x63; 20]),
        ];
        for safe in safes {
            db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
                .await?;
        }
        let poisoned = safes[0];
        let owner = Address::from([0x64; 20]);

        let batch_sizes = Arc::new(StdMutex::new(Vec::new()));
        let recorded = batch_sizes.clone();
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds().returning(move |batch, _| {
            recorded.lock().expect("lock").push(batch.len());
            // A contract that burns the gas of the shared call makes its batch-mates fail; alone it only
            // fails itself.
            let shared = batch.len() > 1 && batch.contains(&poisoned);
            Ok(batch
                .iter()
                .map(|safe| {
                    if shared || *safe == poisoned {
                        Err(RpcError::MulticallFailure(0, "out of gas".into()))
                    } else {
                        Ok(snapshot_of(owner, 1))
                    }
                })
                .collect())
        });
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        for safe in safes {
            refresh.state.mark_safe_owner_snapshot_pending(safe);
        }
        // The two healthy Safes are stored once they are retried on their own.
        refresh.store(&db, 2).await;

        for safe in &safes[1..] {
            assert_eq!(db.get_safe_owners(None, *safe).await?, vec![owner]);
        }
        assert_eq!(db.get_safe_owners_synced_block(None, poisoned).await?, None);
        let sizes = batch_sizes.lock().expect("lock").clone();
        assert_eq!(sizes[0], 3, "the first read is one batch");
        assert!(
            sizes[1..].iter().all(|size| *size == 1),
            "retries are batches of one: {sizes:?}"
        );
        assert_eq!(
            refresh.state.unsynced_safe_owner_snapshots(),
            1,
            "only the failing Safe is unsynced"
        );

        Ok(())
    }

    #[tokio::test]
    async fn safe_owner_refresh_closes_its_channel_when_the_task_keeps_failing() {
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds()
            .returning(|_, _| panic!("simulated task failure"));
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        refresh
            .state
            .mark_safe_owner_snapshot_pending(Address::from([0x67; 20]));

        // Every attempt of the task panics (the mock stays poisoned after its first panic). The supervisor
        // restarts it a bounded number of times and then gives up; the closed channel is how the indexing
        // loop learns that the refresh is gone.
        let closed = tokio::time::timeout(Duration::from_secs(10), refresh.results.next())
            .await
            .expect("the channel closes");
        assert!(closed.is_none());
    }

    #[tokio::test]
    async fn safe_owner_refresh_worker_stops_when_the_supervisor_is_aborted() {
        let calls = Arc::new(StdAtomicUsize::new(0));
        let mut rpc = MockHoprIndexerOps::new();
        let counter = calls.clone();
        rpc.expect_get_safe_owners_and_thresholds().returning(move |_, _| {
            counter.fetch_add(1, StdOrdering::SeqCst);
            Err(RpcError::Other("node unavailable".into()))
        });

        let state = IndexerState::default();
        let (tx, results) = channel::<SafeSnapshotRead>(SAFE_SNAPSHOT_CONCURRENCY * 2);
        let supervisor = tokio::spawn(supervise_safe_owner_refresh(
            Arc::new(rpc),
            state.clone(),
            Arc::new(AtomicU64::new(200)),
            tx,
            fast_timings(),
        ));
        state.mark_safe_owner_snapshot_pending(Address::from([0x68; 20]));

        tokio::time::timeout(Duration::from_secs(10), async {
            while calls.load(StdOrdering::SeqCst) < 2 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the worker keeps retrying the failing reads");

        supervisor.abort();
        assert!(supervisor.await.is_err_and(|error| error.is_cancelled()));
        drop(results);

        // Let an in-flight call finish, then the count must stay put although every read keeps failing.
        sleep(Duration::from_millis(100)).await;
        let after_abort = calls.load(StdOrdering::SeqCst);
        sleep(Duration::from_millis(300)).await;
        assert_eq!(
            calls.load(StdOrdering::SeqCst),
            after_abort,
            "the worker was left running"
        );
    }

    /// The refresh storing a snapshot end to end on a real PostgreSQL.
    #[tokio::test]
    #[ignore = "needs PostgreSQL, run with `just test-postgres-schema`"]
    async fn postgres_safe_owner_refresh_stores_the_snapshot() -> anyhow::Result<()> {
        let scratch = crate::test_postgres::ScratchPostgres::create().await?;
        let db = scratch.db.clone();
        let (safe_one, safe_two) = (Address::from([0x71; 20]), Address::from([0x72; 20]));
        let (stale_owner, current_owner) = (Address::from([0x73; 20]), Address::from([0x74; 20]));
        for safe in [safe_one, safe_two] {
            db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
                .await?;
        }
        db.apply_safe_owner_snapshot(None, safe_one, vec![stale_owner], "1".into(), 100)
            .await?;

        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds()
            .returning(move |safes, _| Ok(safes.iter().map(|_| Ok(snapshot_of(current_owner, 2))).collect()));
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        // A fresh database may hold preseeded Safes; only the two created here are refreshed.
        for safe in [safe_one, safe_two] {
            refresh.state.mark_safe_owner_snapshot_pending(safe);
        }
        refresh.store(&db, 2).await;

        for safe in [safe_one, safe_two] {
            assert_eq!(db.get_safe_owners(None, safe).await?, vec![current_owner]);
            assert_eq!(db.get_safe_threshold(None, safe).await?.as_deref(), Some("2"));
            assert_eq!(db.get_safe_owners_synced_block(None, safe).await?, Some(200));
        }
        assert!(
            !db.get_safes_pending_owner_snapshot(None, 200)
                .await?
                .contains(&safe_one)
        );
        assert!(
            !db.get_safes_pending_owner_snapshot(None, 200)
                .await?
                .contains(&safe_two)
        );
        assert_eq!(refresh.state.unsynced_safe_owner_snapshots(), 0);

        drop(refresh);
        scratch.drop_database().await
    }

    #[tokio::test]
    async fn safe_owner_refresh_wakes_for_a_safe_reported_after_it_went_idle() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let safe = Address::from([0x39; 20]);
        let owner = Address::from([0x47; 20]);
        db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
            .await?;

        let reads = Arc::new(StdAtomicUsize::new(0));
        let counter = reads.clone();
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds().returning(move |safes, _| {
            let first = counter.fetch_add(1, StdOrdering::SeqCst) == 0;
            Ok(safes
                .iter()
                .map(|_| {
                    if first {
                        Err(RpcError::Other("rpc down".into()))
                    } else {
                        Ok(snapshot_of(owner, 1))
                    }
                })
                .collect())
        });
        let mut refresh = start_refresh(rpc, 200, fast_timings());

        // Nothing is pending at start: the task idles. A Safe discovered live whose read failed is
        // reported later and still gets its owners.
        tokio::time::sleep(Duration::from_millis(50)).await;
        refresh.state.mark_safe_owner_snapshot_pending(safe);
        refresh.store(&db, 1).await;

        assert_eq!(db.get_safe_owners(None, safe).await?, vec![owner]);
        assert_eq!(reads.load(StdOrdering::SeqCst), 2);

        Ok(())
    }

    #[tokio::test]
    async fn safe_owner_refresh_repins_a_batch_after_a_pruned_state_error() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let safe = Address::from([0x38; 20]);
        db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
            .await?;

        let pinned_blocks = Arc::new(StdMutex::new(Vec::new()));
        let latest_cell = Arc::new(StdMutex::new(None::<Arc<AtomicU64>>));
        let (recorded, latest_for_mock) = (pinned_blocks.clone(), latest_cell.clone());
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds()
            .returning(move |safes, block| {
                recorded.lock().expect("lock").push(block);
                if block == 200 {
                    // The chain moved on while the read was in flight and the node dropped the old state.
                    if let Some(latest) = latest_for_mock.lock().expect("lock").as_ref() {
                        latest.store(230, StdOrdering::SeqCst);
                    }
                    Err(RpcError::Other("missing trie node 0xabc (path )".into()))
                } else {
                    Ok(safes
                        .iter()
                        .map(|_| Ok(snapshot_of(Address::from([0x44; 20]), 1)))
                        .collect())
                }
            });
        let mut refresh = start_refresh(rpc, 200, fast_timings());
        *latest_cell.lock().expect("lock") = Some(refresh.latest.clone());

        refresh.state.mark_safe_owner_snapshot_pending(safe);
        refresh.store(&db, 1).await;

        assert_eq!(*pinned_blocks.lock().expect("lock"), vec![200, 230]);
        assert_eq!(db.get_safe_owners_synced_block(None, safe).await?, Some(230));

        Ok(())
    }

    #[test]
    fn safe_owner_refresh_backs_off_and_settles_on_a_long_tail_interval() {
        let timings = RefreshTimings {
            retry_min: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            long_tail_after: 10,
            long_tail: Duration::from_secs(900),
        };
        let delays = [1, 2, 3, 6, 9, 10].map(|failures| timings.delay_after(failures));
        assert_eq!(
            delays,
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(32),
                Duration::from_secs(60),
                Duration::from_secs(900),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_writes_succeed_on_a_file_database_while_a_refresh_read_is_in_flight() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let url = |name: &str| format!("sqlite://{}?mode=rwc", dir.path().join(name).display());
        let db = BlokliDb::new(&url("index.db"), Some(&url("logs.db")), Default::default()).await?;
        db.ensure_singletons().await?;

        let safe = Address::from([0x3a; 20]);
        db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
            .await?;

        let read_started = Arc::new(StdAtomicBool::new(false));
        let read_finished = Arc::new(StdAtomicBool::new(false));
        let (started, finished) = (read_started.clone(), read_finished.clone());
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_get_safe_owners_and_thresholds().returning(move |safes, _| {
            started.store(true, StdOrdering::SeqCst);
            // A slow RPC read; the multi-thread runtime keeps the test body running meanwhile.
            std::thread::sleep(Duration::from_millis(1000));
            finished.store(true, StdOrdering::SeqCst);
            Ok(safes
                .iter()
                .map(|_| Ok(snapshot_of(Address::from([0x48; 20]), 1)))
                .collect())
        });
        let mut refresh = start_refresh(rpc, 200, fast_timings());
        refresh.state.mark_safe_owner_snapshot_pending(safe);

        while !read_started.load(StdOrdering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Block processing writes (and commits) while the refresh read is in flight.
        db.upsert_safe_owner_state(None, safe, Address::from([0x49; 20]), true, 201, 0, 0)
            .await?;
        assert!(
            !read_finished.load(StdOrdering::SeqCst),
            "the write must complete while the refresh read is still in flight"
        );

        refresh.store(&db, 1).await;
        // The event above the read block (201 > 200) is kept on top of the snapshot.
        assert!(
            db.get_safe_owners(None, safe)
                .await?
                .contains(&Address::from([0x49; 20]))
        );

        Ok(())
    }

    #[derive(Clone, Default)]
    struct RejectingLogHandler {
        collect_called: Arc<StdAtomicBool>,
    }

    #[async_trait]
    impl ChainLogHandler for RejectingLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            self.collect_called.store(true, StdOrdering::SeqCst);
            Ok(())
        }

        fn should_process_log(&self, _log: &SerializableLog) -> bool {
            false
        }
    }

    #[derive(Clone, Default)]
    struct DispatchTrackingLogHandler {
        collect_called: Arc<StdAtomicBool>,
    }

    #[async_trait]
    impl ChainLogHandler for DispatchTrackingLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            self.collect_called.store(true, StdOrdering::SeqCst);
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct BatchTrackingLogHandler {
        batch_size: Arc<StdAtomicUsize>,
        single_log_calls: Arc<StdAtomicUsize>,
    }

    #[async_trait]
    impl ChainLogHandler for BatchTrackingLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            self.single_log_calls.fetch_add(1, StdOrdering::SeqCst);
            Ok(())
        }

        fn supports_atomic_batches(&self) -> bool {
            true
        }

        async fn collect_log_events(
            &self,
            logs: Vec<SerializableLog>,
            _is_synced: bool,
            _prefetched: PrefetchedLogData,
        ) -> crate::errors::Result<()> {
            self.batch_size.store(logs.len(), StdOrdering::SeqCst);
            Ok(())
        }
    }

    /// Handler whose multi-log atomic batch always fails, to exercise the fallback in
    /// `process_block`; the single-log batches of the fallback succeed and are counted.
    #[derive(Clone)]
    struct FailingBatchLogHandler {
        single_log_calls: Arc<StdAtomicUsize>,
        /// Produces the error the batch fails with.
        error: fn() -> CoreEthereumIndexerError,
    }

    #[async_trait]
    impl ChainLogHandler for FailingBatchLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            self.single_log_calls.fetch_add(1, StdOrdering::SeqCst);
            Ok(())
        }

        fn supports_atomic_batches(&self) -> bool {
            true
        }

        async fn collect_log_events(
            &self,
            logs: Vec<SerializableLog>,
            _is_synced: bool,
            _prefetched: PrefetchedLogData,
        ) -> crate::errors::Result<()> {
            if logs.len() > 1 {
                return Err((self.error)());
            }

            self.single_log_calls.fetch_add(1, StdOrdering::SeqCst);
            Ok(())
        }
    }

    /// Logs and pre-fetched chain data handed to one batch attempt.
    type BatchAttempt = (Vec<SerializableLog>, PrefetchedLogData);

    /// Handler whose multi-log atomic batch fails with a transient transport RPC error a fixed
    /// number of times before it succeeds, to exercise the batch replay in `process_block`.
    #[derive(Clone)]
    struct TransientBatchLogHandler {
        /// Number of batch calls made so far.
        batch_calls: Arc<StdAtomicUsize>,
        /// Number of leading batch calls that fail with the transient error.
        transient_failures: usize,
        /// Notified when an attempt starts, so a test can act while the attempt holds the
        /// processing lock.
        attempt_started: Option<Arc<Notify>>,
        /// Indexer state to mark as verification-failed when an attempt starts.
        verification_failure: Option<IndexerState>,
        /// Logs and pre-fetched chain data of every attempt, in call order.
        received: Arc<StdMutex<Vec<BatchAttempt>>>,
    }

    #[async_trait]
    impl ChainLogHandler for TransientBatchLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            Ok(())
        }

        fn supports_atomic_batches(&self) -> bool {
            true
        }

        async fn collect_log_events(
            &self,
            logs: Vec<SerializableLog>,
            _is_synced: bool,
            prefetched: PrefetchedLogData,
        ) -> crate::errors::Result<()> {
            self.received
                .lock()
                .expect("received batches mutex should not be poisoned")
                .push((logs.clone(), prefetched));

            if let Some(attempt_started) = &self.attempt_started {
                attempt_started.notify_one();
            }

            if let Some(indexer_state) = &self.verification_failure {
                indexer_state.mark_verification_failed();
            }

            if self.batch_calls.fetch_add(1, StdOrdering::SeqCst) < self.transient_failures {
                // What the retry layer reports once it gives up on a 503.
                return Err(CoreEthereumIndexerError::RpcError(RpcError::AlloyRpcError(
                    TransportErrorKind::custom_str("Max retries exceeded 503 Service Unavailable"),
                )));
            }

            Ok(())
        }
    }

    /// Handler whose whole-block batch fails with `ProcessError`, and whose per-log replay then
    /// fails transiently a fixed number of times before succeeding.
    #[derive(Clone)]
    struct FallbackTransientLogHandler {
        /// Number of single-log batch calls made so far.
        single_log_calls: Arc<StdAtomicUsize>,
        /// Number of leading single-log calls that fail with the transient error.
        transient_failures: usize,
        /// Notified when a single-log attempt starts.
        attempt_started: Option<Arc<Notify>>,
    }

    #[async_trait]
    impl ChainLogHandler for FallbackTransientLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            Ok(())
        }

        fn supports_atomic_batches(&self) -> bool {
            true
        }

        async fn collect_log_events(
            &self,
            logs: Vec<SerializableLog>,
            _is_synced: bool,
            _prefetched: PrefetchedLogData,
        ) -> crate::errors::Result<()> {
            if logs.len() > 1 {
                return Err(CoreEthereumIndexerError::ProcessError("log cannot be decoded".into()));
            }

            if let Some(attempt_started) = &self.attempt_started {
                attempt_started.notify_one();
            }

            if self.single_log_calls.fetch_add(1, StdOrdering::SeqCst) < self.transient_failures {
                return Err(CoreEthereumIndexerError::RpcError(RpcError::AlloyRpcError(
                    TransportErrorKind::custom_str("Max retries exceeded 503 Service Unavailable"),
                )));
            }

            Ok(())
        }
    }

    /// Handler that fails its whole-block batch with a transient RPC error after marking
    /// verification failed, to exercise the halt path from inside a batch retry.
    #[derive(Clone)]
    struct HaltingBatchLogHandler {
        address: Address,
        topic: B256,
        indexer_state: IndexerState,
        first_batch_attempted: Arc<Notify>,
        second_block_attempted: Arc<Notify>,
    }

    #[async_trait]
    impl ChainLogHandler for HaltingBatchLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            vec![self.address]
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            vec![self.topic]
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            Ok(())
        }

        fn supports_atomic_batches(&self) -> bool {
            true
        }

        async fn collect_log_events(
            &self,
            logs: Vec<SerializableLog>,
            _is_synced: bool,
            _prefetched: PrefetchedLogData,
        ) -> crate::errors::Result<()> {
            match logs.first().map(|log| log.block_number) {
                Some(1) => {
                    self.indexer_state.mark_verification_failed();
                    self.first_batch_attempted.notify_one();
                    Err(CoreEthereumIndexerError::RpcError(RpcError::AlloyRpcError(
                        TransportErrorKind::custom_str("Max retries exceeded 503 Service Unavailable"),
                    )))
                }
                Some(2) => {
                    self.second_block_attempted.notify_one();
                    Ok(())
                }
                _ => Ok(()),
            }
        }
    }

    /// Handler recording, per block, when its pre-fetch started and finished.
    #[derive(Clone, Default)]
    struct PrefetchTrackingLogHandler {
        /// Block ids in the order their pre-fetch was started.
        prefetch_order: Arc<StdMutex<Vec<u64>>>,
        /// Number of pre-fetches currently in flight and the maximum ever observed.
        in_flight: Arc<StdAtomicUsize>,
        max_in_flight: Arc<StdAtomicUsize>,
    }

    #[async_trait]
    impl ChainLogHandler for PrefetchTrackingLogHandler {
        fn contract_addresses(&self) -> Vec<Address> {
            Vec::new()
        }

        fn contract_addresses_map(&self) -> Arc<ContractAddresses> {
            Arc::new(ContractAddresses::default())
        }

        fn contract_address_topics(&self, _contract: Address) -> Vec<B256> {
            Vec::new()
        }

        async fn collect_log_event(&self, _log: SerializableLog, _is_synced: bool) -> crate::errors::Result<()> {
            Ok(())
        }

        async fn prefetch_log_data(&self, logs: &[SerializableLog], _is_synced: bool) -> PrefetchedLogData {
            let block_number = logs.first().map(|log| log.block_number).unwrap_or_default();
            self.prefetch_order
                .lock()
                .expect("prefetch order mutex should not be poisoned")
                .push(block_number);

            let in_flight = self.in_flight.fetch_add(1, StdOrdering::SeqCst) + 1;
            self.max_in_flight.fetch_max(in_flight, StdOrdering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.in_flight.fetch_sub(1, StdOrdering::SeqCst);

            PrefetchedTransactions::from([(
                Hash::from(logs.first().map(|log| log.tx_hash).unwrap_or_default()),
                vec![block_number as u8],
            )])
            .into()
        }
    }

    #[tokio::test]
    async fn test_prefetch_block_data_overlaps_blocks_but_preserves_order() -> anyhow::Result<()> {
        let handler = PrefetchTrackingLogHandler::default();

        let blocks = (1_u64..=8)
            .map(|block_number| BlockWithLogs {
                block_id: block_number,
                logs: BTreeSet::from([SerializableLog {
                    address: Address::new(b"my address 123456789"),
                    tx_hash: Hash::create(&[format!("tx {block_number}").as_bytes()]).into(),
                    block_number,
                    ..Default::default()
                }]),
            })
            .collect::<Vec<_>>();

        let stream = Indexer::<MockHoprIndexerOps, PrefetchTrackingLogHandler, BlokliDb>::prefetch_block_data(
            &handler,
            futures::stream::iter(blocks),
            true,
        );
        let results = stream.collect::<Vec<_>>().await;

        // Blocks are handed to the consumer strictly in canonical order, each with its own data.
        let consumed = results.iter().map(|(block, _)| block.block_id).collect::<Vec<_>>();
        assert_eq!(consumed, (1_u64..=8).collect::<Vec<_>>());
        for (block, prefetched) in &results {
            assert_eq!(
                prefetched.transactions.values().next(),
                Some(&vec![block.block_id as u8])
            );
        }

        // ... while several blocks were fetched at the same time, which is the point of the pipeline.
        assert!(
            handler.max_in_flight.load(StdOrdering::SeqCst) > 1,
            "pre-fetches should overlap"
        );
        assert!(
            handler.max_in_flight.load(StdOrdering::SeqCst) <= BLOCK_PREFETCH_DEPTH,
            "pre-fetch depth should stay bounded"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_marks_rejected_log_processed_without_dispatching() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = RejectingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            ..Default::default()
        };
        db.store_log(log.clone()).await?;

        let result = Indexer::<MockHoprIndexerOps, RejectingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: log.block_number,
                logs: BTreeSet::from([log.clone()]),
            },
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(!handler.collect_called.load(StdOrdering::SeqCst));
        assert_eq!(
            db.get_log(log.block_number, log.tx_index, log.log_index)
                .await?
                .processed,
            Some(true)
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_skips_log_already_marked_processed() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            ..Default::default()
        };
        db.store_log(log.clone()).await?;
        db.set_log_processed(log.clone()).await?;

        // Blocks are re-delivered routinely - an interrupted historical run re-streams its whole
        // range - and a log applied twice re-runs handler writes that are not all idempotent.
        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: log.block_number,
                logs: BTreeSet::from([log.clone()]),
            },
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(!handler.collect_called.load(StdOrdering::SeqCst));

        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_dispatches_reorg_replacement_at_a_processed_position() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let orphaned = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"orphaned block"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            ..Default::default()
        };
        db.store_log(orphaned.clone()).await?;
        db.set_log_processed(orphaned.clone()).await?;

        // A reorganisation can put a different log at the same position, so keying the skip on the
        // position alone would drop the canonical event and never apply it.
        let canonical = SerializableLog {
            block_hash: Hash::create(&[b"canonical block"]).into(),
            ..orphaned
        };
        db.store_log(canonical.clone()).await?;

        let block = BlockWithLogs {
            block_id: canonical.block_number,
            logs: BTreeSet::from([canonical]),
        };

        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            block.clone(),
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(handler.collect_called.load(StdOrdering::SeqCst));

        // ...and once applied, the canonical log is a replay like any other: storing it replaced the
        // orphaned row, so the processed identity now carries the canonical hash and matches.
        handler.collect_called.store(false, StdOrdering::SeqCst);

        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            block,
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(!handler.collect_called.load(StdOrdering::SeqCst));

        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_dispatches_log_that_was_never_stored() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            ..Default::default()
        };

        // Token logs are filtered out of the logs DB, so a log with no stored status must still be
        // dispatched rather than mistaken for one that was already processed.
        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: log.block_number,
                logs: BTreeSet::from([log.clone()]),
            },
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(handler.collect_called.load(StdOrdering::SeqCst));

        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_retries_a_failed_processed_log_read() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 700_001,
            log_index: 2,
            ..Default::default()
        };
        db.store_log(log.clone()).await?;
        inject_pre_write_read_failures(log.block_number, 1);

        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: log.block_number,
                logs: BTreeSet::from([log.clone()]),
            },
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(handler.collect_called.load(StdOrdering::SeqCst));
        assert_eq!(pre_write_read_attempts(log.block_number), 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_stops_when_the_processed_log_read_keeps_failing() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 700_002,
            log_index: 2,
            ..Default::default()
        };
        db.store_log(log.clone()).await?;
        inject_pre_write_read_failures(log.block_number, PRE_WRITE_READ_ATTEMPTS);

        let result = std::panic::AssertUnwindSafe(
            Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
                &db,
                &handler,
                BlockWithLogs {
                    block_id: log.block_number,
                    logs: BTreeSet::from([log.clone()]),
                },
                false,
                false,
                &IndexerState::default(),
                false,
                PrefetchedLogData::default(),
            ),
        )
        .catch_unwind()
        .await;

        assert!(result.is_err(), "an unrecoverable processed-log read must panic");
        assert!(!handler.collect_called.load(StdOrdering::SeqCst));
        assert_eq!(pre_write_read_attempts(log.block_number), PRE_WRITE_READ_ATTEMPTS);
        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_counts_a_failed_indexed_block_update() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 700_003,
            log_index: 2,
            ..Default::default()
        };
        db.store_log(log.clone()).await?;
        // Without the marker row the indexed-block update fails on every attempt.
        chain_info::Entity::delete_many().exec(db.conn(TargetDb::Index)).await?;
        let indexer_state = IndexerState::default();

        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: log.block_number,
                logs: BTreeSet::from([log.clone()]),
            },
            false,
            false,
            &indexer_state,
            true,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert_eq!(indexer_state.failed_indexed_block_updates(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_marks_removed_log_processed_without_dispatching() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = DispatchTrackingLogHandler::default();
        let log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            removed: true,
            ..Default::default()
        };
        db.store_log(log.clone()).await?;

        let result = Indexer::<MockHoprIndexerOps, DispatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: log.block_number,
                logs: BTreeSet::from([log.clone()]),
            },
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert!(!handler.collect_called.load(StdOrdering::SeqCst));
        assert_eq!(
            db.get_log(log.block_number, log.tx_index, log.log_index)
                .await?
                .processed,
            Some(true)
        );

        Ok(())
    }

    /// Stores two logs of one block and runs `process_block` against the given handler.
    ///
    /// Returns the processing result and the stored logs, in the order they were stored.
    async fn process_block_with<U>(
        db: &BlokliDb,
        handler: &U,
        indexer_state: &IndexerState,
        prefetched: PrefetchedLogData,
    ) -> anyhow::Result<(Option<()>, Vec<SerializableLog>)>
    where
        U: ChainLogHandler + Send + Sync + 'static,
    {
        let first_log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my first tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            ..Default::default()
        };
        let second_log = SerializableLog {
            tx_hash: Hash::create(&[b"my second tx hash"]).into(),
            tx_index: 2,
            log_index: 3,
            ..first_log.clone()
        };
        db.store_logs(vec![first_log.clone(), second_log.clone()]).await?;
        let block = BlockWithLogs {
            block_id: first_log.block_number,
            logs: BTreeSet::from([first_log, second_log]),
        };
        // The order `process_block` hands the block's logs to the handler.
        let ordered_logs = block.logs.iter().cloned().collect::<Vec<_>>();

        let result = Indexer::<MockHoprIndexerOps, U, BlokliDb>::process_block(
            db,
            handler,
            block,
            false,
            false,
            indexer_state,
            false,
            prefetched,
        )
        .await;

        Ok((result, ordered_logs))
    }

    #[tokio::test]
    async fn test_process_block_retries_individually_when_the_batch_itself_failed() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = FailingBatchLogHandler {
            single_log_calls: Arc::new(StdAtomicUsize::new(0)),
            // A failure raised by the batch rolled it back, so replaying its logs is safe.
            error: || CoreEthereumIndexerError::ProcessError("log cannot be decoded".into()),
        };

        let (processed, _logs) =
            process_block_with(&db, &handler, &IndexerState::default(), PrefetchedLogData::default()).await?;

        assert!(processed.is_some());
        assert_eq!(handler.single_log_calls.load(StdOrdering::SeqCst), 2);

        Ok(())
    }

    #[tokio::test]
    async fn test_process_block_replays_a_batch_that_failed_with_a_transient_rpc_error() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let received = Arc::new(StdMutex::new(Vec::new()));
        let handler = TransientBatchLogHandler {
            batch_calls: Arc::new(StdAtomicUsize::new(0)),
            transient_failures: 2,
            attempt_started: None,
            verification_failure: None,
            received: received.clone(),
        };
        // Non-empty pre-fetched chain data: every replay must get the same data as the original
        // batch instead of fetching or dropping it.
        let mut prefetched = PrefetchedLogData::from(PrefetchedTransactions::from([(
            Hash::create(&[b"my first tx hash"]),
            vec![1, 2, 3],
        )]));
        prefetched.safe_discovery_logs.insert(
            (Address::from([0x22; 20]), 100),
            vec![SerializableLog {
                address: Address::from([0x22; 20]),
                block_number: 100,
                ..Default::default()
            }],
        );

        let (processed, logs) = process_block_with(&db, &handler, &IndexerState::default(), prefetched.clone()).await?;

        assert!(processed.is_some());
        // Both failed batches were replayed instead of falling back to per-log processing.
        assert_eq!(handler.batch_calls.load(StdOrdering::SeqCst), 3);
        for log in logs.clone() {
            assert_eq!(
                db.get_log(log.block_number, log.tx_index, log.log_index)
                    .await?
                    .processed,
                Some(true)
            );
        }

        // Every attempt received the expected logs in the same order and the same pre-fetched data.
        let attempts = received.lock().expect("received batches mutex should not be poisoned");
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0].0, logs);
        for (attempt_logs, attempt_prefetched) in attempts.iter() {
            assert_eq!(attempt_logs, &logs);
            assert_eq!(attempt_prefetched.transactions, prefetched.transactions);
            assert_eq!(attempt_prefetched.safe_discovery_logs, prefetched.safe_discovery_logs);
        }

        Ok(())
    }

    /// A synchronized API read must not wait for the whole RPC outage: the batch releases the
    /// processing lock while it waits to retry.
    #[tokio::test]
    async fn test_process_block_releases_the_processing_lock_between_batch_retries() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let indexer_state = IndexerState::default();
        let attempt_started = Arc::new(Notify::new());
        let handler = TransientBatchLogHandler {
            batch_calls: Arc::new(StdAtomicUsize::new(0)),
            transient_failures: 2,
            attempt_started: Some(attempt_started.clone()),
            verification_failure: None,
            received: Arc::new(StdMutex::new(Vec::new())),
        };

        // The read waits for the first attempt, so the processing lock is held when it queues
        // behind it. Tokio's fair RwLock then hands the read the lock during a backoff, before the
        // next attempt takes it again.
        let (block_result, calls_when_read) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                process_block_with(&db, &handler, &indexer_state, PrefetchedLogData::default()),
                async {
                    attempt_started.notified().await;
                    indexer_state
                        .read_synchronized(Duration::from_secs(1), async {
                            handler.batch_calls.load(StdOrdering::SeqCst)
                        })
                        .await
                }
            )
        })
        .await
        .expect("the batch must release the processing lock while it waits to retry");

        let (processed, _logs) = block_result?;
        let calls_when_read = calls_when_read.expect("the watermark read must not time out");
        assert!(processed.is_some());
        assert_eq!(handler.batch_calls.load(StdOrdering::SeqCst), 3);
        assert!(
            calls_when_read < 3,
            "the read must run between retries, not only after the block completes (batch calls: {calls_when_read})"
        );

        Ok(())
    }

    /// The per-log fallback may already have committed and published earlier logs, so a read that
    /// took the lock during a retry would miss them: the lock stays held there.
    #[tokio::test]
    async fn test_process_block_keeps_the_processing_lock_during_a_per_log_retry() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let indexer_state = IndexerState::default();
        let attempt_started = Arc::new(Notify::new());
        let handler = FallbackTransientLogHandler {
            single_log_calls: Arc::new(StdAtomicUsize::new(0)),
            transient_failures: 1,
            attempt_started: Some(attempt_started.clone()),
        };

        // The read queues while the first log is replayed and can only run once the block is
        // complete, because the fallback keeps the processing lock across its retry.
        let (block_result, second_log_processed_when_read) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                process_block_with(&db, &handler, &indexer_state, PrefetchedLogData::default()),
                async {
                    attempt_started.notified().await;
                    indexer_state
                        .read_synchronized(Duration::from_secs(1), async {
                            db.get_log(100, 2, 3).await.ok().and_then(|log| log.processed)
                        })
                        .await
                }
            )
        })
        .await
        .expect("the block must complete while the read waits for it");

        let (processed, _logs) = block_result?;
        assert!(processed.is_some());
        // Two logs, and the first log's first attempt fails transiently.
        assert_eq!(handler.single_log_calls.load(StdOrdering::SeqCst), 3);
        assert_eq!(
            second_log_processed_when_read.expect("the watermark read must not time out"),
            Some(true),
            "the read must only observe the block once every log of it is processed"
        );

        Ok(())
    }

    /// A reorg correction writes state at the block before its logs are dispatched, so the
    /// whole-block batch must keep the processing lock across a retry.
    #[tokio::test]
    async fn test_process_block_keeps_the_processing_lock_after_a_reorg_correction() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let indexer_state = IndexerState::default();
        let attempt_started = Arc::new(Notify::new());
        let handler = TransientBatchLogHandler {
            batch_calls: Arc::new(StdAtomicUsize::new(0)),
            transient_failures: 1,
            attempt_started: Some(attempt_started.clone()),
            verification_failure: None,
            received: Arc::new(StdMutex::new(Vec::new())),
        };

        let removed_log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my removed tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            removed: true,
            ..Default::default()
        };
        let canonical_log = SerializableLog {
            tx_hash: Hash::create(&[b"my canonical tx hash"]).into(),
            tx_index: 2,
            log_index: 3,
            removed: false,
            ..removed_log.clone()
        };
        db.store_logs(vec![removed_log.clone(), canonical_log.clone()]).await?;

        // The removed log makes `detect_reorg` fire; `handle_reorg` finds no channel state to
        // correct and returns Ok, which is what keeps the lock held for the batch below.
        let (block_result, canonical_processed_when_read) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                Indexer::<MockHoprIndexerOps, TransientBatchLogHandler, BlokliDb>::process_block(
                    &db,
                    &handler,
                    BlockWithLogs {
                        block_id: canonical_log.block_number,
                        logs: BTreeSet::from([removed_log.clone(), canonical_log.clone()]),
                    },
                    false,
                    false,
                    &indexer_state,
                    false,
                    PrefetchedLogData::default(),
                ),
                async {
                    attempt_started.notified().await;
                    indexer_state
                        .read_synchronized(Duration::from_secs(1), async {
                            db.get_log(100, 2, 3).await.ok().and_then(|log| log.processed)
                        })
                        .await
                }
            )
        })
        .await
        .expect("the block must complete while the read waits for it");

        assert!(block_result.is_some());
        // One failing attempt and one successful replay of the block's only dispatchable log.
        assert_eq!(handler.batch_calls.load(StdOrdering::SeqCst), 2);
        assert_eq!(
            canonical_processed_when_read.expect("the watermark read must not time out"),
            Some(true),
            "the read must only observe the block once every log of it is processed"
        );

        Ok(())
    }

    /// Verification can fail while a batch waits to retry. The batch must not be replayed and
    /// `process_block` must return without marking anything, so the caller can take its halt path.
    #[tokio::test]
    async fn test_process_block_stops_a_batch_retry_when_verification_fails() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let indexer_state = IndexerState::default();
        let handler = TransientBatchLogHandler {
            batch_calls: Arc::new(StdAtomicUsize::new(0)),
            // Never recover on its own: only the verification check can stop the retries.
            transient_failures: usize::MAX,
            attempt_started: None,
            verification_failure: Some(indexer_state.clone()),
            received: Arc::new(StdMutex::new(Vec::new())),
        };

        let (processed, logs) = tokio::time::timeout(
            HALT_SETUP_TIMEOUT,
            process_block_with(&db, &handler, &indexer_state, PrefetchedLogData::default()),
        )
        .await
        .expect("a halted block must return instead of parking")?;

        assert!(processed.is_none());
        assert_eq!(handler.batch_calls.load(StdOrdering::SeqCst), 1);
        for log in logs {
            assert_eq!(
                db.get_log(log.block_number, log.tx_index, log.log_index)
                    .await?
                    .processed,
                Some(false),
                "a halted block must not mark its logs processed"
            );
        }

        Ok(())
    }

    /// The verification check must run after the retry has taken the lock again. A synchronized
    /// read can hold the lock while the flag is set, and a check made before re-acquiring would
    /// let the next attempt through once the read releases it.
    #[tokio::test]
    async fn test_process_block_checks_verification_after_reacquiring_the_lock() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let indexer_state = IndexerState::default();
        let attempt_started = Arc::new(Notify::new());
        let handler = TransientBatchLogHandler {
            batch_calls: Arc::new(StdAtomicUsize::new(0)),
            // Never recover on its own: only the verification check can stop the retries.
            transient_failures: usize::MAX,
            attempt_started: Some(attempt_started.clone()),
            verification_failure: None,
            received: Arc::new(StdMutex::new(Vec::new())),
        };

        let block = tokio::spawn({
            let db = db.clone();
            let handler = handler.clone();
            let indexer_state = indexer_state.clone();
            async move { process_block_with(&db, &handler, &indexer_state, PrefetchedLogData::default()).await }
        });

        // The first attempt holds the processing lock. Queue a read behind it: tokio's fair lock
        // hands the read the lock when the retry releases it for the backoff, so the retry's
        // re-acquire then waits behind the read.
        attempt_started.notified().await;
        let read_guard = indexer_state.acquire_watermark_lock().await;

        // While a writer waits, a fair RwLock refuses new readers. Waiting until a read cannot be
        // taken at once shows that the retry is queued behind the held read.
        tokio::time::timeout(HALT_SETUP_TIMEOUT, async {
            while indexer_state.acquire_watermark_lock().now_or_never().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the retry must queue for the processing lock");

        // The flag is set while the retry waits for the lock.
        indexer_state.mark_verification_failed();
        drop(read_guard);

        let (processed, _logs) = tokio::time::timeout(HALT_SETUP_TIMEOUT, block)
            .await
            .expect("the halted block must return")??;

        assert!(processed.is_none());
        assert_eq!(handler.batch_calls.load(StdOrdering::SeqCst), 1);

        Ok(())
    }

    #[tokio::test]
    #[should_panic(expected = "unknown transaction outcome")]
    async fn test_process_block_does_not_replay_a_batch_whose_outcome_is_unknown() {
        let db = BlokliDb::new_in_memory().await.expect("in-memory db");
        let handler = FailingBatchLogHandler {
            single_log_calls: Arc::new(StdAtomicUsize::new(0)),
            // A commit that fails leaves the batch possibly durable and already published, so its
            // logs must not be replayed.
            error: || CoreEthereumIndexerError::DbApiError(DbSqlError::Construction("commit failed".into())),
        };

        let _ = process_block_with(&db, &handler, &IndexerState::default(), PrefetchedLogData::default()).await;
    }

    #[tokio::test]
    #[should_panic(expected = "unknown transaction outcome")]
    async fn test_process_block_does_not_replay_a_batch_that_failed_with_a_json_rpc_error() {
        let db = BlokliDb::new_in_memory().await.expect("in-memory db");
        let handler = FailingBatchLogHandler {
            single_log_calls: Arc::new(StdAtomicUsize::new(0)),
            // The node answered, so replaying the batch would fail the same way: only transport
            // failures are replayed, and every other non-processing error still panics.
            error: || {
                CoreEthereumIndexerError::RpcError(RpcError::AlloyRpcError(AlloyRpcError::ErrorResp(ErrorPayload {
                    code: -32000,
                    message: "execution reverted".into(),
                    data: None,
                })))
            },
        };

        let _ = process_block_with(&db, &handler, &IndexerState::default(), PrefetchedLogData::default()).await;
    }

    #[tokio::test]
    async fn test_process_block_batches_dispatchable_logs_and_marks_them_processed() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let handler = BatchTrackingLogHandler::default();
        let first_log = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: vec![Hash::create(&[b"my topic"]).into()],
            data: vec![1, 2, 3],
            tx_hash: Hash::create(&[b"my first tx hash"]).into(),
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_index: 1,
            block_number: 100,
            log_index: 2,
            ..Default::default()
        };
        let second_log = SerializableLog {
            tx_hash: Hash::create(&[b"my second tx hash"]).into(),
            tx_index: 2,
            log_index: 3,
            ..first_log.clone()
        };
        db.store_logs(vec![first_log.clone(), second_log.clone()]).await?;

        let result = Indexer::<MockHoprIndexerOps, BatchTrackingLogHandler, BlokliDb>::process_block(
            &db,
            &handler,
            BlockWithLogs {
                block_id: first_log.block_number,
                logs: BTreeSet::from([first_log.clone(), second_log.clone()]),
            },
            false,
            false,
            &IndexerState::default(),
            false,
            PrefetchedLogData::default(),
        )
        .await;

        assert!(result.is_some());
        assert_eq!(handler.batch_size.load(StdOrdering::SeqCst), 2);
        assert_eq!(handler.single_log_calls.load(StdOrdering::SeqCst), 0);
        assert_eq!(
            db.get_log(first_log.block_number, first_log.tx_index, first_log.log_index)
                .await?
                .processed,
            Some(true)
        );
        assert_eq!(
            db.get_log(second_log.block_number, second_log.tx_index, second_log.log_index)
                .await?
                .processed,
            Some(true)
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_indexer_refreshes_safe_filters_after_safe_discovery() -> anyhow::Result<()> {
        let mut rpc = mock_rpc();
        let db = BlokliDb::new_in_memory().await?;
        let indexer_state = IndexerState::default();
        let cfg = IndexerConfig::default();

        let primary_address = Address::new(b"my address 123456789");
        let primary_topic = B256::from_slice(Hash::create(&[b"my topic"]).as_ref());
        let safe_address = Address::new(b"safe address 1234567");

        let handlers = SafeRefreshHandler {
            contract_addresses: Arc::new(ContractAddresses {
                announcements: primary_address,
                ..ContractAddresses::default()
            }),
            db: db.clone(),
            indexer_state: indexer_state.clone(),
            primary_topic,
            safe_address,
            safe_created: Arc::new(StdAtomicBool::new(false)),
        };

        let first_block = BlockWithLogs {
            block_id: 1,
            logs: BTreeSet::from([SerializableLog {
                address: primary_address,
                topics: vec![primary_topic.0],
                data: vec![1, 2, 3],
                tx_hash: Hash::create(&[b"tx-1"]).into(),
                block_hash: Hash::create(&[b"block-1"]).into(),
                tx_index: 0,
                block_number: 1,
                log_index: 0,
                ..Default::default()
            }]),
        };
        let second_block = BlockWithLogs {
            block_id: 2,
            logs: BTreeSet::new(),
        };

        rpc.expect_block_number().returning(|| Ok(10));
        rpc.expect_get_channel_closure_notice_period()
            .returning(|| Ok(Duration::from_secs(1)));
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |start: &u64, filters: &FilterSet, is_synced: &bool| {
                *start == 0
                    && !*is_synced
                    && !filters
                        .no_token
                        .iter()
                        .any(|filter| filter.matches_address(AlloyAddress::from_hopr_address(safe_address)))
            })
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::iter(vec![first_block]))));
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |start: &u64, filters: &FilterSet, is_synced: &bool| {
                *start == 0
                    && !*is_synced
                    && filters
                        .no_token
                        .iter()
                        .any(|filter| filter.matches_address(AlloyAddress::from_hopr_address(safe_address)))
            })
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::iter(vec![second_block]))));
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |start: &u64, filters: &FilterSet, is_synced: &bool| {
                *start == 11
                    && *is_synced
                    && filters
                        .no_token
                        .iter()
                        .any(|filter| filter.matches_address(AlloyAddress::from_hopr_address(safe_address)))
            })
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));

        let indexer = Indexer::new(rpc, handlers, db.clone(), cfg, indexer_state).without_panic_on_completion();

        let start_result = indexer.start().await;
        let abort_handle = start_result.expect("indexer should start successfully");
        assert_eq!(db.get_safe_contract_addresses(None).await?, vec![safe_address]);
        abort_handle.abort();

        Ok(())
    }

    /// Returns an indexer configuration with fast sync that starts at `start_block`.
    fn test_indexer_config(start_block: u64) -> IndexerConfig {
        IndexerConfig::new(
            start_block,
            true,
            false,
            false,
            None,
            None,
            "/tmp/test_data".to_string(),
            1000,
            10,
        )
    }

    async fn setup_single_contract_env(
        addr: Address,
        contracts: ContractAddresses,
    ) -> anyhow::Result<(BlokliDb, MockChainLogHandler)> {
        let db = BlokliDb::new_in_memory().await?;
        let topic = Hash::create(&[b"my topic"]);
        db.ensure_logs_origin(vec![(addr, topic)]).await?;

        let mut handlers = MockChainLogHandler::new();
        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .return_const(vec![B256::from_slice(topic.as_ref())]);
        handlers.expect_contract_addresses_map().return_const(contracts);
        Ok((db, handlers))
    }

    // The indexer must take the head lag sample after it commits the block.
    #[tokio::test]
    async fn test_indexer_head_lag_sampling_near_tip_and_backlog() -> anyhow::Result<()> {
        let addr = Address::new(b"my address 123456789");
        let head_block = 10;
        let block_id = head_block + 1;

        // Near the tip: the indexer commits the block, then samples the cached header timestamp.
        let (db, handlers) = setup_single_contract_env(addr, ContractAddresses::default()).await?;
        let samples = Arc::new(StdAtomicUsize::new(0));
        let sampled = samples.clone();
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_subscribe_tip().returning(|| None);
        rpc.expect_cached_confirmed_block()
            .times(usize::from(cfg!(feature = "telemetry")))
            .return_const(Some(head_block));
        rpc.expect_block_number().times(2).returning(move || Ok(head_block));
        rpc.expect_get_channel_closure_notice_period()
            .returning(|| Ok(Duration::from_secs(1)));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |start: &u64, _, is_synced: &bool| *start == block_id && *is_synced)
            .return_once(move |_, _, _| {
                Ok(Box::pin(futures::stream::iter(vec![BlockWithLogs {
                    block_id,
                    logs: BTreeSet::new(),
                }])))
            });
        rpc.expect_cached_header_timestamp()
            .times(usize::from(cfg!(feature = "telemetry")))
            .returning(move |block| {
                assert_eq!(block, block_id);
                sampled.fetch_add(1, StdOrdering::SeqCst);
                Some(1_700_000_000)
            });

        let indexer = Indexer::new(
            rpc,
            handlers,
            db,
            test_indexer_config(block_id),
            IndexerState::default(),
        )
        .without_panic_on_completion();
        let abort_handle = indexer.start().await?;
        for _ in 0..100 {
            if samples.load(StdOrdering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        abort_handle.abort();
        assert_eq!(
            samples.load(StdOrdering::SeqCst),
            usize::from(cfg!(feature = "telemetry"))
        );

        // A backlog block far behind the confirmed tip: the indexer skips the header lookup.
        let (db, handlers) = setup_single_contract_env(addr, ContractAddresses::default()).await?;
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_subscribe_tip().returning(|| None);
        rpc.expect_block_number().times(2).returning(move || Ok(head_block));
        rpc.expect_cached_confirmed_block()
            .times(usize::from(cfg!(feature = "telemetry")))
            .return_const(Some(block_id + HEAD_LAG_SAMPLE_WINDOW + 1));
        rpc.expect_get_channel_closure_notice_period()
            .returning(|| Ok(Duration::from_secs(1)));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |start: &u64, _, is_synced: &bool| *start == block_id && *is_synced)
            .return_once(move |_, _, _| {
                Ok(Box::pin(futures::stream::iter(vec![BlockWithLogs {
                    block_id,
                    logs: BTreeSet::new(),
                }])))
            });
        rpc.expect_cached_header_timestamp().never();

        let indexer = Indexer::new(
            rpc,
            handlers,
            db,
            test_indexer_config(block_id),
            IndexerState::default(),
        )
        .without_panic_on_completion();
        let abort_handle = indexer.start().await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        abort_handle.abort();

        // Without a confirmed height, the sample is skipped and no RPC call occurs. Then check the
        // boundaries of the window.
        let mut rpc = MockHoprIndexerOps::new();
        rpc.expect_cached_confirmed_block()
            .times(usize::from(cfg!(feature = "telemetry")))
            .return_const(None);
        rpc.expect_cached_header_timestamp().never();
        rpc.expect_block_number().never();
        maybe_record_head_lag(&rpc, 1);

        assert!(is_near_confirmed_tip(100, 100));
        assert!(is_near_confirmed_tip(100, 100 - HEAD_LAG_SAMPLE_WINDOW));
        assert!(!is_near_confirmed_tip(100, 100 - HEAD_LAG_SAMPLE_WINDOW - 1));
        assert!(is_near_confirmed_tip(10, 11));
        Ok(())
    }

    #[tokio::test]
    async fn test_indexer_halts_without_processing_blocks_when_verification_failed() -> anyhow::Result<()> {
        let addr = Address::new(b"my address 123456789");
        let (db, mut handlers) = setup_single_contract_env(addr, ContractAddresses::default()).await?;

        let head_block = 10;
        let block = BlockWithLogs {
            block_id: head_block + 1,
            logs: build_announcement_logs(addr, 1, head_block + 1, 1)?
                .into_iter()
                .collect(),
        };

        let processed = Arc::new(Notify::new());
        let processed_for_handler = processed.clone();
        handlers.expect_collect_log_event().returning(move |_, _| {
            processed_for_handler.notify_one();
            Ok(())
        });

        let stream_requested = Arc::new(Notify::new());
        let requested_for_rpc = stream_requested.clone();
        let mut rpc = mock_rpc();
        rpc.expect_block_number().times(2).returning(move || Ok(head_block));
        rpc.expect_get_channel_closure_notice_period()
            .returning(|| Ok(Duration::from_secs(1)));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |start: &u64, _, is_synced: &bool| *start == head_block + 1 && *is_synced)
            .return_once(move |_, _, _| {
                requested_for_rpc.notify_one();
                Ok(Box::pin(futures::stream::iter(vec![block])))
            });

        let indexer_state = IndexerState::default();
        indexer_state.mark_verification_failed();
        let indexer = Indexer::new(
            rpc,
            handlers,
            db.clone(),
            test_indexer_config(head_block + 1),
            indexer_state,
        )
        .without_panic_on_completion();

        let abort_handle = indexer.start().await?;
        wait_for_setup(&stream_requested, "stream_requested").await;
        assert_halts_without_progress(processed.notified(), "indexer must not process a block after halt").await;
        abort_handle.abort();
        assert_eq!(db.get_logs_count(None, None).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_historical_phase_halts_before_storing_the_next_block_when_verification_failed() -> anyhow::Result<()>
    {
        let addr = Address::new(b"my address 123456789");
        let (db, mut handlers) = setup_single_contract_env(addr, ContractAddresses::default()).await?;

        let indexer_state = IndexerState::default();
        let state_for_handler = indexer_state.clone();
        let first_processed = Arc::new(Notify::new());
        let second_processed = Arc::new(Notify::new());
        let first_for_handler = first_processed.clone();
        let second_for_handler = second_processed.clone();
        handlers.expect_collect_log_event().returning(move |log, _| {
            match log.block_number {
                1 => {
                    state_for_handler.mark_verification_failed();
                    first_for_handler.notify_one();
                }
                2 => second_for_handler.notify_one(),
                _ => {}
            }
            Ok(())
        });

        let first_block = BlockWithLogs {
            block_id: 1,
            logs: build_announcement_logs(addr, 1, 1, 0)?.into_iter().collect(),
        };
        let second_block = BlockWithLogs {
            block_id: 2,
            logs: build_announcement_logs(addr, 1, 2, 0)?.into_iter().collect(),
        };
        let mut rpc = mock_rpc();
        rpc.expect_block_number().times(2).returning(|| Ok(2));
        rpc.expect_get_channel_closure_notice_period()
            .returning(|| Ok(Duration::from_secs(1)));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(|start: &u64, _, is_synced: &bool| *start == 1 && !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::iter(vec![first_block, second_block]))));

        let indexer = Indexer::new(rpc, handlers, db.clone(), test_indexer_config(1), indexer_state.clone())
            .without_panic_on_completion();
        let task = tokio::spawn(async move { indexer.start().await });

        wait_for_setup(&first_processed, "first_processed").await;
        assert_halts_without_progress(
            second_processed.notified(),
            "historical loop must not process block after failure",
        )
        .await;
        assert!(indexer_state.verification_failed());
        assert_eq!(db.get_logs_count(None, None).await?, 1);
        tokio::time::timeout(HALT_SETUP_TIMEOUT, task).await???.abort();
        Ok(())
    }

    /// A batch that stops because verification failed must leave the historical phase and release
    /// the startup wait, instead of parking inside `process_block`.
    #[tokio::test]
    async fn test_historical_phase_returns_when_verification_fails_during_a_batch_retry() -> anyhow::Result<()> {
        let addr = Address::new(b"my address 123456789");
        let topic = Hash::create(&[b"my topic"]);
        let db = BlokliDb::new_in_memory().await?;
        db.ensure_logs_origin(vec![(addr, topic)]).await?;

        let indexer_state = IndexerState::default();
        let first_batch_attempted = Arc::new(Notify::new());
        let second_block_attempted = Arc::new(Notify::new());
        let handler = HaltingBatchLogHandler {
            address: addr,
            topic: B256::from_slice(topic.as_ref()),
            indexer_state: indexer_state.clone(),
            first_batch_attempted: first_batch_attempted.clone(),
            second_block_attempted: second_block_attempted.clone(),
        };

        let first_block = BlockWithLogs {
            block_id: 1,
            logs: build_announcement_logs(addr, 1, 1, 0)?.into_iter().collect(),
        };
        let second_block = BlockWithLogs {
            block_id: 2,
            logs: build_announcement_logs(addr, 1, 2, 0)?.into_iter().collect(),
        };
        let mut rpc = mock_rpc();
        rpc.expect_block_number().times(2).returning(|| Ok(2));
        rpc.expect_get_channel_closure_notice_period()
            .returning(|| Ok(Duration::from_secs(1)));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(|start: &u64, _, is_synced: &bool| *start == 1 && !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::iter(vec![first_block, second_block]))));

        let indexer = Indexer::new(rpc, handler, db.clone(), test_indexer_config(1), indexer_state.clone())
            .without_panic_on_completion();
        let task = tokio::spawn(async move { indexer.start().await });

        wait_for_setup(&first_batch_attempted, "first_batch_attempted").await;
        assert_halts_without_progress(
            second_block_attempted.notified(),
            "historical loop must not process the next block after a batch halt",
        )
        .await;
        assert!(indexer_state.verification_failed());
        assert_eq!(db.get_logs_count(None, None).await?, 1);
        // The startup wait must be released instead of hanging on a parked batch.
        tokio::time::timeout(HALT_SETUP_TIMEOUT, task).await???.abort();
        Ok(())
    }

    #[tokio::test]
    async fn test_persisted_verification_halt_skips_startup_without_rpc_calls() -> anyhow::Result<()> {
        let addr = Address::new(b"my address 123456789");
        let db = BlokliDb::new_in_memory().await?;
        db.set_verification_failed_at(Some(11)).await?;

        for verify_finalized in [true, false] {
            let fresh = IndexerState::default();
            let mut handlers = MockChainLogHandler::new();
            handlers.expect_contract_addresses().return_const(vec![addr]);
            handlers
                .expect_contract_addresses_map()
                .return_const(ContractAddresses::default());
            handlers.expect_contract_address_topics().return_const(Vec::new());

            let indexer = Indexer::new(
                MockHoprIndexerOps::new(),
                handlers,
                db.clone(),
                IndexerConfig {
                    verify_finalized,
                    ..Default::default()
                },
                fresh.clone(),
            );
            let handle = tokio::time::timeout(Duration::from_secs(1), indexer.start()).await??;
            assert!(fresh.verification_failed());
            handle.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_stored_block_logs_match_the_canonical_no_token_set() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let announcement_address = Address::from([0x11; 20]);
        let token_address = Address::from([0x22; 20]);

        let mut handlers = MockChainLogHandler::new();
        handlers
            .expect_contract_addresses()
            .return_const(vec![announcement_address, token_address]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses {
                token: token_address,
                ..ContractAddresses::default()
            });
        handlers.expect_contract_address_topics().return_const(Vec::new());

        let base_log = build_announcement_logs(announcement_address, 1, 11, 0)?.remove(0);
        let token_log = SerializableLog {
            address: token_address,
            topics: vec![Approval::SIGNATURE_HASH.0],
            data: vec![1, 2, 3],
            tx_index: 1,
            block_number: 11,
            block_hash: Hash::create(&[b"block 11"]).into(),
            tx_hash: Hash::create(&[b"token tx"]).into(),
            log_index: 1,
            removed: false,
            ..Default::default()
        };
        let block = BlockWithLogs {
            block_id: 11,
            logs: BTreeSet::from([base_log.clone(), token_log]),
        };

        Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::store_block_logs(&db, &handlers, &block).await?;
        let stored = db.get_logs(Some(11), Some(0)).await?;
        assert_eq!(stored.len(), 1);
        let static_addresses = BTreeSet::from([announcement_address, token_address]);
        assert!(compare_logs(&stored, &[base_log], &static_addresses).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_post_finality_verification_subscribes_only_when_enabled() -> anyhow::Result<()> {
        let addr = Address::new(b"my address 123456789");
        for (verify_finalized, expected_calls) in [(true, 1usize), (false, 0usize)] {
            let (db, handlers) = setup_single_contract_env(addr, ContractAddresses::default()).await?;
            let head_block = 10;
            let subscribe_calls = Arc::new(StdAtomicUsize::new(0));
            let calls = subscribe_calls.clone();
            let mut rpc = MockHoprIndexerOps::new();
            rpc.expect_subscribe_tip().returning(move || {
                calls.fetch_add(1, StdOrdering::SeqCst);
                None
            });
            rpc.expect_block_number().times(2).returning(move || Ok(head_block));
            rpc.expect_get_channel_closure_notice_period()
                .returning(|| Ok(Duration::from_secs(1)));
            rpc.expect_try_stream_logs()
                .times(1)
                .withf(move |start: &u64, _, is_synced: &bool| *start == head_block + 1 && *is_synced)
                .return_once(|_, _, _| Ok(Box::pin(futures::stream::empty())));

            let mut cfg = test_indexer_config(head_block + 1);
            cfg.verify_finalized = verify_finalized;
            let indexer = Indexer::new(rpc, handlers, db, cfg, IndexerState::default()).without_panic_on_completion();
            let abort_handle = indexer.start().await?;
            assert_eq!(subscribe_calls.load(StdOrdering::SeqCst), expected_calls);
            abort_handle.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_indexer_should_check_the_db_for_last_processed_block_and_supply_none_if_none_is_found()
    -> anyhow::Result<()> {
        let mut handlers = MockChainLogHandler::new();
        let mut rpc = mock_rpc();
        let db = BlokliDb::new_in_memory().await?;

        let addr = Address::new(b"my address 123456789");
        let topic = Hash::create(&[b"my topic"]);
        db.ensure_logs_origin(vec![(addr, topic)]).await?;

        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(topic.as_ref())]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses::default());

        let head_block = 1000;
        rpc.expect_block_number().times(2).returning(move || Ok(head_block));

        let (tx, rx) = unbounded::<BlockWithLogs>();
        rpc.expect_try_stream_logs()
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == 0 && !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(rx)));
        rpc.expect_try_stream_logs()
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == head_block + 1 && *is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));

        let indexer = Indexer::new(
            rpc,
            handlers,
            db.clone(),
            IndexerConfig::default(),
            IndexerState::default(),
        )
        .without_panic_on_completion();

        let (indexing, _) = join!(indexer.start(), async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            tx.close_channel()
        });
        assert!(indexing.is_ok());

        Ok(())
    }

    #[tokio::test]
    async fn test_indexer_should_check_the_db_for_last_processed_block_and_supply_it_when_found() -> anyhow::Result<()>
    {
        let mut handlers = MockChainLogHandler::new();
        let mut rpc = mock_rpc();
        let db = BlokliDb::new_in_memory().await?;
        let head_block = 1000;
        let latest_block = 15u64;

        let addr = Address::new(b"my address 123456789");
        let topic = Hash::create(&[b"my topic"]);

        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(topic.as_ref())]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses::default());

        db.ensure_logs_origin(vec![(addr, topic)]).await?;

        rpc.expect_block_number().times(2).returning(move || Ok(head_block));

        let (tx, rx) = unbounded::<BlockWithLogs>();
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == latest_block + 1 && !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(rx)));
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == head_block + 1 && *is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));

        // insert and process latest block
        let log_1 = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: [Hash::create(&[b"my topic"]).into()].into(),
            data: [1, 2, 3, 4].into(),
            tx_index: 1u64,
            block_number: latest_block,
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            log_index: 1u64,
            removed: false,
            processed: Some(false),
            ..Default::default()
        };
        assert!(db.store_log(log_1.clone()).await.is_ok());
        assert!(db.set_logs_processed(Some(latest_block), Some(0)).await.is_ok());
        assert!(db.update_logs_checksums().await.is_ok());

        let indexer = Indexer::new(
            rpc,
            handlers,
            db.clone(),
            IndexerConfig {
                fast_sync: false,
                ..Default::default()
            },
            IndexerState::default(),
        )
        .without_panic_on_completion();

        let (indexing, _) = join!(indexer.start(), async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            tx.close_channel()
        });
        assert!(indexing.is_ok());

        Ok(())
    }

    #[tokio::test]
    async fn test_indexer_should_pass_blocks_that_are_finalized() -> anyhow::Result<()> {
        let mut handlers = MockChainLogHandler::new();
        let mut rpc = mock_rpc();
        let db = BlokliDb::new_in_memory().await?;

        let cfg = IndexerConfig::default();

        let addr = Address::new(b"my address 123456789");
        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses::default());

        let (mut tx, rx) = unbounded::<BlockWithLogs>();
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |x: &u64, _y: &FilterSet, _: &bool| *x == 0)
            .return_once(move |_, _, _| Ok(Box::pin(rx)));

        let head_block = 1000;
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == head_block + 1 && *is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));
        rpc.expect_block_number().returning(move || Ok(head_block));

        rpc.expect_get_hopr_balance()
            .withf(move |x| x == &Address::new(b"my safe address 1234"))
            .returning(move |_| Ok(HoprBalance::default()));

        rpc.expect_get_hopr_allowance()
            .withf(move |x, y| x == &Address::new(b"my safe address 1234") && y == &Address::from([0; 20]))
            .returning(move |_, _| Ok(HoprBalance::default()));

        let finalized_block = BlockWithLogs {
            block_id: head_block - 1,
            logs: BTreeSet::from_iter(build_announcement_logs(*BOB, 4, head_block - 1, 23)?),
        };
        let head_allowing_finalization = BlockWithLogs {
            block_id: head_block,
            logs: BTreeSet::new(),
        };

        // called once per block which is finalizable
        handlers
            .expect_collect_log_event()
            // .times(2)
            .times(finalized_block.logs.len())
            .returning(|_, _| Ok(()));

        assert!(tx.start_send(finalized_block.clone()).is_ok());
        assert!(tx.start_send(head_allowing_finalization.clone()).is_ok());

        let indexer =
            Indexer::new(rpc, handlers, db.clone(), cfg, IndexerState::default()).without_panic_on_completion();
        let _ = join!(indexer.start(), async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            tx.close_channel()
        });

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_indexer_fast_sync_full_with_resume() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        let addr = Address::new(b"my address 123456789");
        let topic = Hash::create(&[b"my topic"]);

        // Run 1: Fast sync enabled, index empty
        {
            let logs = vec![
                build_announcement_logs(*BOB, 1, 1, 1)?,
                build_announcement_logs(*BOB, 1, 2, 1)?,
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();

            assert!(db.ensure_logs_origin(vec![(addr, topic)]).await.is_ok());

            for log in logs {
                assert!(db.store_log(log).await.is_ok());
            }
            assert!(db.update_logs_checksums().await.is_ok());
            assert_eq!(db.get_logs_block_numbers(None, None, Some(true)).await?.len(), 0);
            assert_eq!(db.get_logs_block_numbers(None, None, Some(false)).await?.len(), 2);

            let (tx, rx) = unbounded::<BlockWithLogs>();

            let head_block = 5;
            let mut rpc = mock_rpc();
            rpc.expect_block_number().returning(move || Ok(head_block));
            rpc.expect_try_stream_logs()
                .times(1)
                .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == 3 && !*is_synced)
                .return_once(move |_, _, _| Ok(Box::pin(rx)));
            rpc.expect_try_stream_logs()
                .times(1)
                .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == head_block + 1 && *is_synced)
                .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));

            let mut handlers = MockChainLogHandler::new();
            handlers.expect_contract_addresses().return_const(vec![addr]);
            handlers
                .expect_contract_address_topics()
                .withf(move |x| x == &addr)
                .return_const(vec![B256::from_slice(topic.as_ref())]);
            handlers
                .expect_collect_log_event()
                .times(2)
                .withf(move |l, _| [1, 2].contains(&l.block_number))
                .returning(|_, _| Ok(()));
            handlers
                .expect_contract_address_topics()
                .withf(move |x| x == &addr)
                .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
            handlers
                .expect_contract_addresses_map()
                .return_const(ContractAddresses::default());

            let indexer_cfg = IndexerConfig::new(
                0,
                true,
                false,
                false,
                None,
                None,
                "/tmp/test_data".to_string(),
                1000,
                10,
            );
            let indexer = Indexer::new(rpc, handlers, db.clone(), indexer_cfg, IndexerState::default())
                .without_panic_on_completion();
            let (indexing, _) = join!(indexer.start(), async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                tx.close_channel()
            });
            assert!(indexing.is_ok());

            assert_eq!(db.get_logs_block_numbers(None, None, Some(true)).await?.len(), 2);
            assert_eq!(db.get_logs_block_numbers(None, None, Some(false)).await?.len(), 0);

            // At the end we need to simulate that the index is not empty,
            // thus storing some data.
            db.insert_account(
                None,
                AccountEntry {
                    public_key: *ALICE_OKP.public(),
                    chain_addr: *ALICE,
                    entry_type: AccountType::NotAnnounced,
                    safe_address: None,
                    key_id: 0.into(),
                },
            )
            .await?;
            db.insert_account(
                None,
                AccountEntry {
                    public_key: *BOB_OKP.public(),
                    chain_addr: *BOB,
                    entry_type: AccountType::NotAnnounced,
                    safe_address: None,
                    key_id: 0.into(),
                },
            )
            .await?;
        }

        // Run 2: Fast sync enabled, index not empty, resume after 2 logs
        {
            let logs = vec![
                build_announcement_logs(*BOB, 1, 3, 1)?,
                build_announcement_logs(*BOB, 1, 4, 1)?,
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();

            assert!(db.ensure_logs_origin(vec![(addr, topic)]).await.is_ok());

            for log in logs {
                assert!(db.store_log(log).await.is_ok());
            }
            assert!(db.update_logs_checksums().await.is_ok());
            assert_eq!(db.get_logs_block_numbers(None, None, Some(true)).await?.len(), 2);
            assert_eq!(db.get_logs_block_numbers(None, None, Some(false)).await?.len(), 2);

            let (tx, rx) = unbounded::<BlockWithLogs>();

            let head_block = 5;
            let mut rpc = mock_rpc();
            rpc.expect_block_number().returning(move || Ok(head_block));
            rpc.expect_try_stream_logs()
                .times(1)
                .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == 5 && !*is_synced)
                .return_once(move |_, _, _| Ok(Box::pin(rx)));
            rpc.expect_try_stream_logs()
                .times(1)
                .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == head_block + 1 && *is_synced)
                .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));

            let mut handlers = MockChainLogHandler::new();
            handlers.expect_contract_addresses().return_const(vec![addr]);
            handlers
                .expect_contract_address_topics()
                .withf(move |x| x == &addr)
                .return_const(vec![B256::from_slice(topic.as_ref())]);

            handlers
                .expect_collect_log_event()
                .times(2)
                .withf(move |l, _| [3, 4].contains(&l.block_number))
                .returning(|_, _| Ok(()));
            handlers
                .expect_contract_address_topics()
                .withf(move |x| x == &addr)
                .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
            handlers
                .expect_contract_addresses_map()
                .return_const(ContractAddresses::default());

            let indexer_cfg = IndexerConfig::new(
                0,
                true,
                false,
                false,
                None,
                None,
                "/tmp/test_data".to_string(),
                1000,
                10,
            );
            let indexer = Indexer::new(rpc, handlers, db.clone(), indexer_cfg, IndexerState::default())
                .without_panic_on_completion();
            let (indexing, _) = join!(indexer.start(), async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                tx.close_channel()
            });
            assert!(indexing.is_ok());

            assert_eq!(db.get_logs_block_numbers(None, None, Some(true)).await?.len(), 4);
            assert_eq!(db.get_logs_block_numbers(None, None, Some(false)).await?.len(), 0);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_pre_start_fails_when_configured_snapshot_restore_fails() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let rpc = mock_rpc();
        let handlers = MockChainLogHandler::new();
        let temp_dir = tempfile::tempdir()?;

        let indexer = Indexer::new(
            rpc,
            handlers,
            db,
            IndexerConfig::new(
                0,
                true,
                true,
                false,
                Some("file:///definitely/missing/snapshot.tar.xz".to_string()),
                Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string()),
                temp_dir.path().display().to_string(),
                1000,
                10,
            ),
            IndexerState::default(),
        );

        let error = indexer
            .pre_start()
            .await
            .expect_err("configured snapshot bootstrap failures must abort startup");
        let mut contains_missing_file = error.to_string().contains("Local file not found")
            || error.to_string().contains("No such file or directory");
        let mut source = StdError::source(&error);
        while let Some(cause) = source {
            if cause.to_string().contains("Local file not found")
                || cause.to_string().contains("No such file or directory")
            {
                contains_missing_file = true;
                break;
            }
            source = cause.source();
        }
        assert!(contains_missing_file, "unexpected snapshot bootstrap error: {error:#}");

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_indexer_should_yield_back_once_the_past_events_are_indexed() -> anyhow::Result<()> {
        let mut handlers = MockChainLogHandler::new();
        let mut rpc = mock_rpc();
        let db = BlokliDb::new_in_memory().await?;

        let cfg = IndexerConfig::default();
        let head_block = 1000;

        // We don't want to index anything really
        let addr = Address::new(b"my address 123456789");
        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses::default());

        let (mut tx, rx) = unbounded::<BlockWithLogs>();
        // Expected to be called once starting at 0 and yield the respective blocks
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == 0 && !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(rx)));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == head_block + 1 && *is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));
        let block_numbers = [head_block - 1, head_block, head_block + 1];

        let blocks: Vec<BlockWithLogs> = block_numbers
            .iter()
            .map(|block_id| BlockWithLogs {
                block_id: *block_id,
                logs: BTreeSet::from_iter(build_announcement_logs(*ALICE, 1, *block_id, 23).unwrap()),
            })
            .collect();

        let block_count = u64::try_from(blocks.len())?;
        for _ in 0..block_count {
            rpc.expect_block_number().returning(move || Ok(head_block));
        }

        for block in blocks.iter() {
            assert!(tx.start_send(block.clone()).is_ok());
        }

        // Generate the expected events to be able to process the blocks
        handlers
            .expect_collect_log_event()
            .times(blocks.len())
            .withf(move |l, _| block_numbers.contains(&l.block_number))
            .returning(|_, _| Ok(()));

        let indexer =
            Indexer::new(rpc, handlers, db.clone(), cfg, IndexerState::default()).without_panic_on_completion();
        indexer.start().await?;

        // Test validates that indexer processes blocks correctly once past events are indexed
        // Event publishing behavior is now handled separately through IndexerState

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_indexer_should_not_reprocess_last_processed_block() -> anyhow::Result<()> {
        let last_processed_block = 100_u64;

        let db = BlokliDb::new_in_memory().await?;

        let addr = Address::new(b"my address 123456789");
        let topic = Hash::create(&[b"my topic"]);
        assert!(db.ensure_logs_origin(vec![(addr, topic)]).await.is_ok());

        // insert and process latest block
        let log_1 = SerializableLog {
            address: Address::new(b"my address 123456789"),
            topics: [Hash::create(&[b"my topic"]).into()].into(),
            data: [1, 2, 3, 4].into(),
            tx_index: 1u64,
            block_number: last_processed_block,
            block_hash: Hash::create(&[b"my block hash"]).into(),
            tx_hash: Hash::create(&[b"my tx hash"]).into(),
            log_index: 1u64,
            removed: false,
            processed: Some(false),
            ..Default::default()
        };
        assert!(db.store_log(log_1.clone()).await.is_ok());
        assert!(db.set_logs_processed(Some(last_processed_block), Some(0)).await.is_ok());
        assert!(db.update_logs_checksums().await.is_ok());

        let (mut tx, rx) = unbounded::<BlockWithLogs>();

        let mut rpc = mock_rpc();
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == last_processed_block + 1 && !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(rx)));
        rpc.expect_try_stream_logs()
            .once()
            .withf(move |x: &u64, _y: &FilterSet, is_synced: &bool| *x == last_processed_block + 2 && *is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(futures::stream::empty())));

        rpc.expect_block_number()
            .times(2)
            .returning(move || Ok(last_processed_block + 1));

        let block = BlockWithLogs {
            block_id: last_processed_block + 1,
            logs: BTreeSet::from_iter(build_announcement_logs(*ALICE, 1, last_processed_block + 1, 23)?),
        };

        tx.start_send(block)?;

        let mut handlers = MockChainLogHandler::new();
        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(topic.as_ref())]);
        handlers
            .expect_contract_address_topics()
            .withf(move |x| x == &addr)
            .return_const(vec![B256::from_slice(Hash::create(&[b"my topic"]).as_ref())]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses::default());
        handlers
            .expect_collect_log_event()
            .once()
            .withf(move |l, _| l.block_number == last_processed_block + 1)
            .returning(|_, _| Ok(()));

        let indexer_cfg = IndexerConfig::new(
            0,
            false,
            false,
            false,
            None,
            None,
            "/tmp/test_data".to_string(),
            1000,
            10,
        );

        let indexer =
            Indexer::new(rpc, handlers, db.clone(), indexer_cfg, IndexerState::default()).without_panic_on_completion();
        indexer.start().await?;

        Ok(())
    }

    /// The running indexer looks up the module of a Safe that has none, also when another Safe keeps failing.
    #[test_log::test(tokio::test)]
    async fn running_indexer_completes_safes_without_a_module() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let (safe, failing_safe) = (Address::from([0x71; 20]), Address::from([0x72; 20]));
        let module = Address::from([0x73; 20]);
        for address in [safe, failing_safe] {
            db.create_safe_contract(None, address, Address::default(), address, 1, 0, 0)
                .await?;
        }

        let head_block = 10;
        let (mut past_tx, past_rx) = unbounded::<BlockWithLogs>();
        past_tx.start_send(BlockWithLogs {
            block_id: head_block,
            ..Default::default()
        })?;
        let mut rpc = mock_rpc();
        rpc.expect_block_number().returning(move || Ok(head_block));
        rpc.expect_try_stream_logs()
            .times(1)
            .withf(|_, _, is_synced| !*is_synced)
            .return_once(move |_, _, _| Ok(Box::pin(past_rx)));
        // No live block arrives: the lookup does not depend on one.
        rpc.expect_try_stream_logs()
            .withf(|_, _, is_synced| *is_synced)
            .returning(|_, _, _| Ok(Box::pin(futures::stream::pending())));
        rpc.expect_get_safe_owners_and_thresholds()
            .returning(|_, _| Err(RpcError::Other("unavailable".into())));
        rpc.expect_get_hopr_module_from_safe().returning(move |address| {
            if address == safe {
                Ok(Some(module))
            } else {
                Err(RpcError::Other("unavailable".into()))
            }
        });

        let addr = Address::new(b"my address 123456789");
        let mut handlers = MockChainLogHandler::new();
        handlers.expect_contract_addresses().return_const(vec![addr]);
        handlers
            .expect_contract_address_topics()
            .return_const(vec![B256::repeat_byte(0x55)]);
        handlers
            .expect_contract_addresses_map()
            .return_const(ContractAddresses::default());

        let indexer = Indexer::new(
            rpc,
            handlers,
            db.clone(),
            IndexerConfig::default(),
            IndexerState::default(),
        )
        .without_panic_on_completion();
        let abort_handle = indexer.start().await?;

        tokio::time::timeout(Duration::from_secs(10), async {
            while db.get_safes_without_module(None).await? != vec![failing_safe] {
                sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        abort_handle.abort();

        let stored = db.get_safe_contract_by_address(None, safe).await?;
        assert_eq!(stored.map(|entry| entry.module_address), Some(module.as_ref().to_vec()));
        Ok(())
    }

    // ==================== Reorg Detection Tests ====================

    #[test]
    fn test_detect_reorg_returns_none_when_no_removed_logs() {
        // Test that blocks with all logs having removed=false return None
        let block = BlockWithLogs {
            block_id: 100,
            logs: BTreeSet::from([
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![1, 2, 3],
                    tx_index: 0,
                    block_number: 100,
                    block_hash: Hash::create(&[b"block 100"]).into(),
                    tx_hash: Hash::create(&[b"tx 0"]).into(),
                    log_index: 0,
                    removed: false,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![4, 5, 6],
                    tx_index: 1,
                    block_number: 100,
                    block_hash: Hash::create(&[b"block 100"]).into(),
                    tx_hash: Hash::create(&[b"tx 1"]).into(),
                    log_index: 1,
                    removed: false,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
            ]),
        };

        let result = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::detect_reorg(&block);
        assert!(result.is_none(), "Expected None when no logs are marked as removed");
    }

    #[test]
    fn test_detect_reorg_detects_single_removed_log() {
        // Test that a single removed log is properly detected
        let block = BlockWithLogs {
            block_id: 200,
            logs: BTreeSet::from([
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![1, 2, 3],
                    tx_index: 0,
                    block_number: 199,
                    block_hash: Hash::create(&[b"block 199"]).into(),
                    tx_hash: Hash::create(&[b"tx 0"]).into(),
                    log_index: 0,
                    removed: true, // This log was reorged
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![4, 5, 6],
                    tx_index: 1,
                    block_number: 200,
                    block_hash: Hash::create(&[b"block 200"]).into(),
                    tx_hash: Hash::create(&[b"tx 1"]).into(),
                    log_index: 1,
                    removed: false,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
            ]),
        };

        let result = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::detect_reorg(&block);
        assert!(result.is_some(), "Expected Some when removed logs are present");

        let reorg_info = result.unwrap();
        assert_eq!(reorg_info.detected_at_block, 200);
        assert_eq!(reorg_info.affected_block_range, (199, 199));
        assert_eq!(reorg_info.removed_log_count, 1);
    }

    #[test]
    fn test_detect_reorg_detects_multiple_removed_logs_same_block() {
        // Test multiple removed logs from the same block
        let block = BlockWithLogs {
            block_id: 150,
            logs: BTreeSet::from([
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![1, 2, 3],
                    tx_index: 0,
                    block_number: 148,
                    block_hash: Hash::create(&[b"block 148"]).into(),
                    tx_hash: Hash::create(&[b"tx 0"]).into(),
                    log_index: 0,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![4, 5, 6],
                    tx_index: 1,
                    block_number: 148,
                    block_hash: Hash::create(&[b"block 148"]).into(),
                    tx_hash: Hash::create(&[b"tx 1"]).into(),
                    log_index: 1,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![7, 8, 9],
                    tx_index: 2,
                    block_number: 150,
                    block_hash: Hash::create(&[b"block 150"]).into(),
                    tx_hash: Hash::create(&[b"tx 2"]).into(),
                    log_index: 2,
                    removed: false,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
            ]),
        };

        let result = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::detect_reorg(&block);
        assert!(result.is_some(), "Expected Some when removed logs are present");

        let reorg_info = result.unwrap();
        assert_eq!(reorg_info.detected_at_block, 150);
        assert_eq!(reorg_info.affected_block_range, (148, 148));
        assert_eq!(reorg_info.removed_log_count, 2);
    }

    #[test]
    fn test_detect_reorg_detects_multiple_removed_logs_different_blocks() {
        // Test removed logs from different blocks - calculates correct range
        let block = BlockWithLogs {
            block_id: 300,
            logs: BTreeSet::from([
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![1, 2, 3],
                    tx_index: 0,
                    block_number: 295,
                    block_hash: Hash::create(&[b"block 295"]).into(),
                    tx_hash: Hash::create(&[b"tx 0"]).into(),
                    log_index: 0,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![4, 5, 6],
                    tx_index: 1,
                    block_number: 297,
                    block_hash: Hash::create(&[b"block 297"]).into(),
                    tx_hash: Hash::create(&[b"tx 1"]).into(),
                    log_index: 1,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![7, 8, 9],
                    tx_index: 2,
                    block_number: 299,
                    block_hash: Hash::create(&[b"block 299"]).into(),
                    tx_hash: Hash::create(&[b"tx 2"]).into(),
                    log_index: 2,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![10, 11, 12],
                    tx_index: 3,
                    block_number: 300,
                    block_hash: Hash::create(&[b"block 300"]).into(),
                    tx_hash: Hash::create(&[b"tx 3"]).into(),
                    log_index: 3,
                    removed: false,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
            ]),
        };

        let result = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::detect_reorg(&block);
        assert!(result.is_some(), "Expected Some when removed logs are present");

        let reorg_info = result.unwrap();
        assert_eq!(reorg_info.detected_at_block, 300);
        assert_eq!(
            reorg_info.affected_block_range,
            (295, 299),
            "Should span from min (295) to max (299) affected block"
        );
        assert_eq!(reorg_info.removed_log_count, 3);
    }

    #[test]
    fn test_detect_reorg_calculates_correct_affected_range() {
        // Test that min/max calculation works correctly
        let block = BlockWithLogs {
            block_id: 1000,
            logs: BTreeSet::from([
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![1],
                    tx_index: 0,
                    block_number: 990,
                    block_hash: Hash::create(&[b"block 990"]).into(),
                    tx_hash: Hash::create(&[b"tx 0"]).into(),
                    log_index: 0,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
                SerializableLog {
                    address: Address::new(b"test address 1234567"),
                    topics: vec![Hash::create(&[b"topic"]).into()],
                    data: vec![2],
                    tx_index: 1,
                    block_number: 998,
                    block_hash: Hash::create(&[b"block 998"]).into(),
                    tx_hash: Hash::create(&[b"tx 1"]).into(),
                    log_index: 1,
                    removed: true,
                    processed: None,
                    checksum: None,
                    processed_at: None,
                },
            ]),
        };

        let result = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::detect_reorg(&block);
        assert!(result.is_some());

        let reorg_info = result.unwrap();
        assert_eq!(reorg_info.detected_at_block, 1000);
        assert_eq!(reorg_info.affected_block_range, (990, 998));
        assert_eq!(reorg_info.removed_log_count, 2);
    }

    #[test]
    fn test_detect_reorg_empty_block() {
        // Test that an empty block returns None
        let block = BlockWithLogs {
            block_id: 500,
            logs: BTreeSet::new(),
        };

        let result = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::detect_reorg(&block);
        assert!(result.is_none(), "Expected None for empty block");
    }

    // ==================== Reorg Handling Tests ====================

    fn create_reorg_log_handler(from_block: u64) -> MockChainLogHandler {
        let mut logs_handler = MockChainLogHandler::new();
        logs_handler
            .expect_revert_block_derived_state()
            .with(predicate::eq(from_block))
            .times(1)
            .returning(|_| Ok(()));
        logs_handler
    }

    // Helper function to create a test channel
    async fn create_test_channel(db: &BlokliDb, channel_id: i64) -> anyhow::Result<()> {
        let conn = db.conn(TargetDb::Index);

        // Check if channel already exists
        let existing = Channel::find_by_id(channel_id).one(conn).await?;
        if existing.is_some() {
            return Ok(());
        }

        // Create source and destination accounts if they don't exist; each gets its own chain key
        let source_id: i64 = channel_id * 10;
        let dest_id: i64 = channel_id * 10 + 1;

        let source_exists = Account::find_by_id(source_id).one(conn).await?.is_some();
        if !source_exists {
            let source_account = account::ActiveModel {
                id: Set(source_id),
                chain_key: Set([source_id.to_be_bytes().to_vec(), vec![1u8; 12]].concat()),
                packet_key: Set(format!("source_packet_key_{}", channel_id)),
                published_block: Set(1),
                published_tx_index: Set(0),
                published_log_index: Set(0),
            };
            source_account.insert(conn).await?;
        }

        let dest_exists = Account::find_by_id(dest_id).one(conn).await?.is_some();
        if !dest_exists {
            let dest_account = account::ActiveModel {
                id: Set(dest_id),
                chain_key: Set([dest_id.to_be_bytes().to_vec(), vec![3u8; 12]].concat()),
                packet_key: Set(format!("dest_packet_key_{}", channel_id)),
                published_block: Set(1),
                published_tx_index: Set(0),
                published_log_index: Set(0),
            };
            dest_account.insert(conn).await?;
        }

        let channel_model = channel::ActiveModel {
            id: Set(channel_id),
            concrete_channel_id: Set(format!("test_channel_{}", channel_id)),
            source: Set(source_id),
            destination: Set(dest_id),
        };
        channel_model.insert(conn).await?;
        Ok(())
    }

    // Helper function to create a channel state
    #[allow(clippy::too_many_arguments)]
    async fn create_channel_state(
        db: &BlokliDb,
        channel_id: i64,
        block: u64,
        tx_index: u64,
        log_index: u64,
        balance: [u8; 12],
        status: i16,
        reorg_correction: bool,
    ) -> anyhow::Result<()> {
        let conn = db.conn(TargetDb::Index);
        let state = channel_state::ActiveModel {
            id: Default::default(),
            channel_id: Set(channel_id),
            balance: Set(balance.to_vec()),
            status: Set(status),
            epoch: Set(0),
            ticket_index: Set(0),
            closure_time: Set(None),
            corrupted_state: Set(false),
            published_block: Set(i64::try_from(block)?),
            published_tx_index: Set(i64::try_from(tx_index)?),
            published_log_index: Set(i64::try_from(log_index)?),
            reorg_correction: Set(reorg_correction),
        };
        state.insert(conn).await?;
        Ok(())
    }

    // Helper function to get all channel states for a channel
    async fn get_channel_states(
        db: &BlokliDb,
        channel_id: i64,
    ) -> anyhow::Result<Vec<blokli_db_entity::channel_state::Model>> {
        let conn = db.conn(TargetDb::Index);
        let states = ChannelState::find()
            .filter(channel_state::Column::ChannelId.eq(channel_id))
            .order_by_asc(channel_state::Column::PublishedBlock)
            .order_by_asc(channel_state::Column::PublishedTxIndex)
            .order_by_asc(channel_state::Column::PublishedLogIndex)
            .all(conn)
            .await?;
        Ok(states)
    }

    #[tokio::test]
    async fn test_handle_reorg_single_affected_channel() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        // Create channel
        create_test_channel(&db, 1).await?;

        // Create channel states: block 10, block 50 (valid), block 100 (will be reorged)
        create_channel_state(&db, 1, 10, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 50, 0, 0, [2u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [3u8; 12], 2, false).await?;

        // Simulate reorg affecting blocks 100-100
        let reorg_info = ReorgInfo {
            detected_at_block: 200,
            affected_block_range: (100, 100),
            removed_log_count: 1,
        };

        // Handle the reorg
        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        // Verify correction was made
        assert_eq!(corrected_count, 1, "Expected 1 channel to be corrected");

        // Verify corrective state was inserted
        let states = get_channel_states(&db, 1).await?;
        assert_eq!(states.len(), 4, "Expected 4 states (3 original + 1 corrective)");

        // Find the corrective state
        let corrective_state = states
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Corrective state not found");

        assert_eq!(
            corrective_state.published_block, 200,
            "Corrective state should be at canonical block"
        );
        assert_eq!(
            corrective_state.published_tx_index, 0,
            "Corrective state should have synthetic tx_index"
        );
        assert_eq!(
            corrective_state.published_log_index, 0,
            "Corrective state should have synthetic log_index"
        );
        assert_eq!(
            corrective_state.balance,
            vec![2u8; 12],
            "Corrective state should have balance from last valid state"
        );
        assert_eq!(
            corrective_state.status, 1,
            "Corrective state should have status from last valid state"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_multiple_affected_channels() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        // Create three channels
        create_test_channel(&db, 1).await?;
        create_test_channel(&db, 2).await?;
        create_test_channel(&db, 3).await?;

        // Channel 1: states at blocks 10, 50, 100 (reorged)
        create_channel_state(&db, 1, 10, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 50, 0, 0, [2u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [3u8; 12], 2, false).await?;

        // Channel 2: states at blocks 20, 90 (reorged)
        create_channel_state(&db, 2, 20, 0, 0, [4u8; 12], 1, false).await?;
        create_channel_state(&db, 2, 90, 0, 0, [5u8; 12], 2, false).await?;

        // Channel 3: states at blocks 30, 95 (reorged), 110 (reorged)
        create_channel_state(&db, 3, 30, 0, 0, [6u8; 12], 1, false).await?;
        create_channel_state(&db, 3, 95, 0, 0, [7u8; 12], 2, false).await?;
        create_channel_state(&db, 3, 110, 0, 0, [8u8; 12], 3, false).await?;

        // Simulate reorg affecting blocks 90-110
        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (90, 110),
            removed_log_count: 4,
        };

        // Handle the reorg
        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(90),
            &db,
            &reorg_info,
            150,
            &IndexerState::default(),
        )
        .await?;

        // Verify all 3 channels were corrected
        assert_eq!(corrected_count, 3, "Expected 3 channels to be corrected");

        // Verify channel 1 correction
        let states_1 = get_channel_states(&db, 1).await?;
        let corrective_1 = states_1
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Channel 1 corrective state not found");
        assert_eq!(
            corrective_1.balance,
            vec![2u8; 12],
            "Channel 1 should rollback to block 50 state"
        );

        // Verify channel 2 correction
        let states_2 = get_channel_states(&db, 2).await?;
        let corrective_2 = states_2
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Channel 2 corrective state not found");
        assert_eq!(
            corrective_2.balance,
            vec![4u8; 12],
            "Channel 2 should rollback to block 20 state"
        );

        // Verify channel 3 correction
        let states_3 = get_channel_states(&db, 3).await?;
        let corrective_3 = states_3
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Channel 3 corrective state not found");
        assert_eq!(
            corrective_3.balance,
            vec![6u8; 12],
            "Channel 3 should rollback to block 30 state"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_channel_opened_during_reorg() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        // Create two channels
        create_test_channel(&db, 1).await?;
        create_test_channel(&db, 2).await?;

        // Channel 1: has state before reorg
        create_channel_state(&db, 1, 10, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [2u8; 12], 2, false).await?;

        // Channel 2: ONLY has state during reorg (opened at block 95)
        create_channel_state(&db, 2, 95, 0, 0, [3u8; 12], 1, false).await?;

        // Simulate reorg affecting blocks 90-110
        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (90, 110),
            removed_log_count: 2,
        };

        // Handle the reorg
        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(90),
            &db,
            &reorg_info,
            150,
            &IndexerState::default(),
        )
        .await?;

        // Only channel 1 should be corrected, channel 2 was opened during reorg
        assert_eq!(corrected_count, 1, "Only channel 1 should be corrected");

        // Verify channel 1 has corrective state
        let states_1 = get_channel_states(&db, 1).await?;
        assert!(
            states_1.iter().any(|s| s.reorg_correction),
            "Channel 1 should have corrective state"
        );

        // Verify channel 2 has NO corrective state
        let states_2 = get_channel_states(&db, 2).await?;
        assert!(
            !states_2.iter().any(|s| s.reorg_correction),
            "Channel 2 should NOT have corrective state"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_no_affected_channels() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        // Create channel with states outside reorg range
        create_test_channel(&db, 1).await?;
        create_channel_state(&db, 1, 10, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 50, 0, 0, [2u8; 12], 2, false).await?;

        // Simulate reorg affecting blocks 100-110 (no states in this range)
        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 110),
            removed_log_count: 0,
        };

        // Handle the reorg
        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            150,
            &IndexerState::default(),
        )
        .await?;

        // No channels should be corrected
        assert_eq!(corrected_count, 0, "No channels should be corrected");

        // Verify no corrective states were inserted
        let states = get_channel_states(&db, 1).await?;
        assert!(
            !states.iter().any(|s| s.reorg_correction),
            "No corrective states should be inserted"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_corrective_state_fields() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // Create states with specific values to verify they're copied correctly
        create_channel_state(&db, 1, 50, 1, 2, [42u8; 12], 5, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [99u8; 12], 9, false).await?;

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 100),
            removed_log_count: 1,
        };

        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        assert_eq!(corrected_count, 1);

        let states = get_channel_states(&db, 1).await?;
        let corrective = states
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Corrective state not found");

        // Verify all fields from last valid state are copied
        assert_eq!(
            corrective.balance,
            vec![42u8; 12],
            "Balance should match last valid state"
        );
        assert_eq!(corrective.status, 5, "Status should match last valid state");
        assert_eq!(corrective.channel_id, 1, "Channel ID should match");

        // Verify synthetic position fields
        assert_eq!(corrective.published_block, 200, "Should use canonical block");
        assert_eq!(corrective.published_tx_index, 0, "Should use synthetic tx_index 0");
        assert_eq!(corrective.published_log_index, 0, "Should use synthetic log_index 0");

        // Verify reorg correction flag
        assert!(corrective.reorg_correction, "reorg_correction flag should be true");

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_preserves_audit_trail() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // Create states
        create_channel_state(&db, 1, 10, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 50, 0, 0, [2u8; 12], 2, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [3u8; 12], 3, false).await?;

        let states_before = get_channel_states(&db, 1).await?;
        let count_before = states_before.len();

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 100),
            removed_log_count: 1,
        };

        Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        let states_after = get_channel_states(&db, 1).await?;

        // Verify audit trail is preserved - nothing deleted, only added
        assert_eq!(
            states_after.len(),
            count_before + 1,
            "Reorg should add corrective state, not delete"
        );

        // Verify all original states still exist
        assert!(
            states_after.iter().any(|s| s.published_block == 10),
            "Block 10 state should still exist"
        );
        assert!(
            states_after.iter().any(|s| s.published_block == 50),
            "Block 50 state should still exist"
        );
        assert!(
            states_after.iter().any(|s| s.published_block == 100),
            "Block 100 state should still exist"
        );

        // Verify corrective state was added
        assert!(
            states_after
                .iter()
                .any(|s| s.reorg_correction && s.published_block == 200),
            "Corrective state should be added"
        );

        Ok(())
    }

    // ==================== Edge Case Tests ====================

    #[tokio::test]
    async fn test_handle_reorg_large_block_range() -> anyhow::Result<()> {
        // Test reorg spanning many blocks to verify performance
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // Create states before reorg range
        create_channel_state(&db, 1, 10, 0, 0, [1u8; 12], 1, false).await?;

        // Create many states in reorg range (blocks 100-200)
        for block in 100..=200 {
            create_channel_state(&db, 1, block, 0, 0, [2u8; 12], 1, false).await?;
        }

        let reorg_info = ReorgInfo {
            detected_at_block: 250,
            affected_block_range: (100, 200),
            removed_log_count: 101,
        };

        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            250,
            &IndexerState::default(),
        )
        .await?;

        assert_eq!(
            corrected_count, 1,
            "Should correct one channel despite many affected blocks"
        );

        let states = get_channel_states(&db, 1).await?;
        let corrective = states
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Corrective state not found");

        // Should use last state before reorg (block 10)
        assert_eq!(corrective.balance, vec![1u8; 12]);
        assert_eq!(corrective.published_block, 250);

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_with_no_prior_state() -> anyhow::Result<()> {
        // Channel opened during reorg - should be skipped
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // Only create state in reorg range
        create_channel_state(&db, 1, 100, 0, 0, [1u8; 12], 1, false).await?;

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (95, 105),
            removed_log_count: 1,
        };

        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(95),
            &db,
            &reorg_info,
            150,
            &IndexerState::default(),
        )
        .await?;

        assert_eq!(
            corrected_count, 0,
            "Should skip channel with no prior state (opened during reorg)"
        );

        let states = get_channel_states(&db, 1).await?;
        assert!(
            !states.iter().any(|s| s.reorg_correction),
            "No corrective state should be added"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_same_block_different_positions() -> anyhow::Result<()> {
        // Test correct position ordering within same block
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // Create multiple states at same block with different positions
        create_channel_state(&db, 1, 50, 0, 5, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 50, 1, 0, [2u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 50, 1, 3, [3u8; 12], 1, false).await?;

        // States in reorg range
        create_channel_state(&db, 1, 100, 0, 0, [99u8; 12], 2, false).await?;

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 100),
            removed_log_count: 1,
        };

        Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        let states = get_channel_states(&db, 1).await?;
        let corrective = states
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Corrective state not found");

        // Should use latest state from block 50 (tx=1, log=3)
        assert_eq!(
            corrective.balance,
            vec![3u8; 12],
            "Should use state with highest position in block 50"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_watermark_boundary() -> anyhow::Result<()> {
        // Test reorg exactly at boundary conditions
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // State just before reorg start
        create_channel_state(&db, 1, 99, 9, 9, [1u8; 12], 1, false).await?;

        // State exactly at reorg start
        create_channel_state(&db, 1, 100, 0, 0, [2u8; 12], 2, false).await?;

        // State in middle of reorg range
        create_channel_state(&db, 1, 105, 0, 0, [3u8; 12], 2, false).await?;

        // State exactly at reorg end
        create_channel_state(&db, 1, 110, 0, 0, [4u8; 12], 2, false).await?;

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 110),
            removed_log_count: 3,
        };

        Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        let states = get_channel_states(&db, 1).await?;
        let corrective = states
            .iter()
            .find(|s| s.reorg_correction)
            .expect("Corrective state not found");

        // Should use last state before reorg (block 99)
        assert_eq!(corrective.balance, vec![1u8; 12]);
        assert_eq!(corrective.status, 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_duplicate_correction_attempt() -> anyhow::Result<()> {
        // Test idempotency - second correction should work or be benign
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        create_channel_state(&db, 1, 50, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [2u8; 12], 2, false).await?;

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 100),
            removed_log_count: 1,
        };

        // First correction
        let count1 = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;
        assert_eq!(count1, 1);

        let states_after_first = get_channel_states(&db, 1).await?;
        let corrections_count = states_after_first.iter().filter(|s| s.reorg_correction).count();

        // Second correction attempt at different canonical block
        let count2 = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            201,
            &IndexerState::default(),
        )
        .await?;
        assert_eq!(count2, 1, "Second correction should also succeed");

        let states_after_second = get_channel_states(&db, 1).await?;
        let corrections_count_2 = states_after_second.iter().filter(|s| s.reorg_correction).count();

        assert_eq!(
            corrections_count_2,
            corrections_count + 1,
            "Should add another corrective state"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_concurrent_channels() -> anyhow::Result<()> {
        // Test with many channels affected simultaneously
        let db = BlokliDb::new_in_memory().await?;

        let channel_count = 50; // Use moderate number for test speed

        // Create many channels with states
        for i in 1..=channel_count {
            create_test_channel(&db, i).await?;
            create_channel_state(&db, i, 50, 0, 0, [1u8; 12], 1, false).await?;
            create_channel_state(&db, i, 100, 0, 0, [2u8; 12], 2, false).await?;
        }

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 100),
            removed_log_count: channel_count as usize,
        };

        let corrected_count = Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        assert_eq!(
            i64::try_from(corrected_count)?,
            channel_count,
            "Should correct all affected channels"
        );

        // Verify each channel has corrective state
        for i in 1..=channel_count {
            let states = get_channel_states(&db, i).await?;
            let has_correction = states.iter().any(|s| s.reorg_correction);
            assert!(has_correction, "Channel {} should have corrective state", i);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_handle_reorg_with_reorg_correction_states() -> anyhow::Result<()> {
        // Channel already has reorg correction from previous reorg
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        // Initial state
        create_channel_state(&db, 1, 50, 0, 0, [1u8; 12], 1, false).await?;

        // Previous reorg correction
        create_channel_state(&db, 1, 150, 0, 0, [2u8; 12], 1, true).await?;

        // New states after first reorg
        create_channel_state(&db, 1, 200, 0, 0, [3u8; 12], 2, false).await?;

        // Second reorg affecting block 200
        let reorg_info = ReorgInfo {
            detected_at_block: 250,
            affected_block_range: (200, 200),
            removed_log_count: 1,
        };

        Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(200),
            &db,
            &reorg_info,
            250,
            &IndexerState::default(),
        )
        .await?;

        let states = get_channel_states(&db, 1).await?;

        // Should now have 2 corrective states
        let correction_count = states.iter().filter(|s| s.reorg_correction).count();
        assert_eq!(correction_count, 2, "Should have both reorg corrections");

        // Latest correction should reference previous correction state
        let latest_correction = states
            .iter()
            .filter(|s| s.reorg_correction)
            .max_by_key(|s| s.published_block)
            .unwrap();

        assert_eq!(
            latest_correction.balance,
            vec![2u8; 12],
            "Should use previous correction as base"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_temporal_query_at_reorg_boundary() -> anyhow::Result<()> {
        // Test querying at exact reorg correction position
        let db = BlokliDb::new_in_memory().await?;

        create_test_channel(&db, 1).await?;

        create_channel_state(&db, 1, 50, 0, 0, [1u8; 12], 1, false).await?;
        create_channel_state(&db, 1, 100, 0, 0, [2u8; 12], 2, false).await?;

        let reorg_info = ReorgInfo {
            detected_at_block: 150,
            affected_block_range: (100, 100),
            removed_log_count: 1,
        };

        Indexer::<MockHoprIndexerOps, MockChainLogHandler, BlokliDb>::handle_reorg(
            &create_reorg_log_handler(100),
            &db,
            &reorg_info,
            200,
            &IndexerState::default(),
        )
        .await?;

        // Latest state at or before the exact corrective state position (200, 0, 0)
        let states = get_channel_states(&db, 1).await?;
        let state = states
            .into_iter()
            .rfind(|s| (s.published_block, s.published_tx_index, s.published_log_index) <= (200, 0, 0));
        assert!(state.is_some(), "Should find corrective state");

        let found_state = state.unwrap();
        assert_eq!(
            found_state.balance,
            vec![1u8; 12],
            "Should return corrective state balance"
        );
        assert!(found_state.reorg_correction, "Should be reorg correction state");
        assert_eq!(found_state.published_block, 200, "Should be at synthetic position");
        assert_eq!(found_state.published_tx_index, 0, "Should use synthetic tx_index 0");
        assert_eq!(found_state.published_log_index, 0, "Should use synthetic log_index 0");

        Ok(())
    }

    #[tokio::test]
    async fn test_retry_with_backoff_does_not_repeat_a_successful_operation() {
        let calls = StdAtomicUsize::new(0);

        let result: StdResult<u32, String> = retry_with_backoff(4, Duration::from_millis(1), || {
            calls.fetch_add(1, StdOrdering::SeqCst);
            async { Ok(1) }
        })
        .await;

        assert_eq!(result, Ok(1));
        assert_eq!(calls.load(StdOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_pending_safes_lookup_that_recovers_queues_the_safes() {
        let state = IndexerState::default();
        let calls = StdAtomicUsize::new(0);
        let safes = vec![Address::from([0x51; 20]), Address::from([0x52; 20])];

        let queued = queue_pending_safe_owner_snapshots(
            || {
                let call = calls.fetch_add(1, StdOrdering::SeqCst) + 1;
                let safes = safes.clone();
                async move {
                    if call < 2 {
                        Err("db stall".to_string())
                    } else {
                        Ok(safes)
                    }
                }
            },
            &state,
            3,
            Duration::from_millis(1),
        )
        .await;

        assert_eq!(queued, Ok(2));
        assert_eq!(calls.load(StdOrdering::SeqCst), 2);
        let mut pending = state.take_pending_safe_owner_snapshots();
        pending.sort();
        assert_eq!(pending, safes);
    }

    #[tokio::test]
    async fn test_pending_safes_lookup_that_keeps_failing_returns_the_error() {
        let state = IndexerState::default();
        let calls = StdAtomicUsize::new(0);

        let queued = queue_pending_safe_owner_snapshots(
            || {
                let call = calls.fetch_add(1, StdOrdering::SeqCst) + 1;
                async move { Err::<Vec<Address>, _>(format!("db stall {call}")) }
            },
            &state,
            3,
            Duration::from_millis(1),
        )
        .await;

        assert_eq!(queued, Err("db stall 3".to_string()));
        assert!(state.take_pending_safe_owner_snapshots().is_empty());
    }

    #[tokio::test]
    async fn test_retry_with_backoff_succeeds_once_the_operation_recovers() {
        let calls = StdAtomicUsize::new(0);

        let result: StdResult<usize, String> = retry_with_backoff(5, Duration::from_millis(1), || {
            let call = calls.fetch_add(1, StdOrdering::SeqCst) + 1;
            async move {
                if call < 3 {
                    Err(format!("stall {call}"))
                } else {
                    Ok(call)
                }
            }
        })
        .await;

        assert_eq!(result, Ok(3));
        assert_eq!(calls.load(StdOrdering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_retry_with_backoff_returns_the_last_error_after_the_last_attempt() {
        let calls = StdAtomicUsize::new(0);

        let result: StdResult<(), String> = retry_with_backoff(4, Duration::from_millis(1), || {
            let call = calls.fetch_add(1, StdOrdering::SeqCst) + 1;
            async move { Err(format!("stall {call}")) }
        })
        .await;

        assert_eq!(result, Err("stall 4".to_string()));
        assert_eq!(calls.load(StdOrdering::SeqCst), 4);
    }
}
