//! Background monitor for tracking transaction confirmations
//!
//! This module provides a background task that monitors submitted transactions
//! and updates their status based on on-chain confirmation.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use hopr_types::crypto::types::Hash;
use thiserror::Error;
use tokio::{
    sync::{
        Semaphore,
        mpsc::{self, error::TrySendError},
    },
    time::{Instant, sleep, timeout},
};
use tracing::{debug, error, info, warn};

use crate::{
    fee_recommendation::{GasFeePolicy, RecommendedFees},
    metrics::{
        record_safe_execution, record_safe_inspection_retry, record_trace_failure, record_trace_queue_saturated,
        record_trace_timeout,
    },
    safe_execution::{
        decode_transaction_signer_and_nonce, decode_transaction_summary, decode_transaction_to_address,
        inspect_safe_execution_logs,
    },
    transaction_store::{
        FeePair, SafeExecutionResult, TransactionDiagnosis, TransactionStatus, TransactionStore, UnminedReason,
    },
};

/// A single log entry from a transaction receipt
#[derive(Debug, Clone)]
pub struct ReceiptLog {
    /// Address of the contract that emitted the log
    pub address: [u8; 20],
    /// Log topics (indexed parameters, first topic is event signature)
    pub topics: Vec<[u8; 32]>,
    /// Non-indexed log data
    pub data: Vec<u8>,
}

/// The parts of an Ethereum receipt needed by the monitor.  Keeping status and
/// logs together is deliberate: a Safe outcome must be derived from the same
/// receipt that established outer inclusion.
#[derive(Debug, Clone)]
pub struct TransactionReceipt {
    /// Outer EVM receipt status.
    pub success: bool,
    /// Receipt logs, including Safe execution events.
    pub logs: Vec<ReceiptLog>,
}

/// Trait for querying transaction receipts from the RPC
#[async_trait]
pub trait ReceiptProvider: Send + Sync {
    /// Fetch the complete receipt once. `None` means the transaction is not
    /// mined yet.
    ///
    /// Implementations must derive status and logs from a single receipt
    /// response so the two can never disagree.
    async fn get_transaction_receipt(&self, tx_hash: Hash) -> Result<Option<TransactionReceipt>, String>;

    /// Fetch receipt logs for a confirmed transaction.
    ///
    /// Returns `Ok(Some(logs))` when the receipt exists (even if logs are empty),
    /// `Ok(None)` when the receipt is not found (transaction still pending),
    /// or `Err` on RPC failure.
    async fn get_transaction_receipt_logs(&self, tx_hash: Hash) -> Result<Option<Vec<ReceiptLog>>, String>;

    /// Extract the revert reason from a failed transaction using debug tracing.
    ///
    /// Returns `Ok(Some(reason))` if extracted, `Ok(None)` if tracing
    /// succeeded but no decodable reason was found, or `Err` on RPC failure.
    async fn get_revert_reason(&self, tx_hash: Hash) -> Result<Option<String>, String>;

    /// Whether the RPC node still knows the transaction, mined or pending.
    ///
    /// Returns `Ok(false)` when the node has no record of it, which for an unmined
    /// transaction means it was dropped from the mempool or replaced.
    async fn is_transaction_known(&self, tx_hash: Hash) -> Result<bool, String>;

    /// Number of transactions mined from `address` as of the latest block, i.e. the
    /// next nonce the account can use.
    async fn get_mined_nonce(&self, address: [u8; 20]) -> Result<u64, String>;

    /// Next nonce of `address` counting the transactions the node holds as executable
    /// in its mempool, i.e. the first nonce missing after the contiguous pending run.
    async fn get_pending_nonce(&self, address: [u8; 20]) -> Result<u64, String>;

    /// Fees a transaction should currently be signed with, by the same rule `chainInfo` uses.
    async fn get_recommended_fees(&self) -> Result<RecommendedFees, String>;
}

/// Why a submitted transaction has not been mined by the time it times out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnminedDiagnosis {
    /// The node no longer knows the transaction and its nonce was consumed by another one.
    Replaced,
    /// The node no longer knows the transaction and its nonce is still unused.
    Dropped,
    /// The node holds the transaction, but an earlier nonce of the signer is neither mined
    /// nor pending.
    NonceGap { nonce: u64, missing_nonce: u64 },
    /// The node holds the transaction, every earlier nonce is mined or pending and the
    /// transaction was signed below the recommended fee.
    Underpriced,
    /// The node holds the transaction, an earlier nonce of the signer is still pending and
    /// the transaction was signed at or above the recommended fee: it waits behind earlier
    /// pending transactions.
    Queued,
    /// The node holds the transaction and every earlier nonce is mined, so nothing waits
    /// ahead of it, yet it is unmined. Its fees decide whether it is `Underpriced`; otherwise
    /// no cause can be named.
    Pending,
    /// The transaction was mined after the receipt lookup; the next poll confirms it.
    MinedSinceCheck,
    /// The diagnosis could not be established.
    Unknown,
}

impl UnminedDiagnosis {
    fn label(self) -> &'static str {
        match self {
            UnminedDiagnosis::Replaced => "replaced",
            UnminedDiagnosis::Dropped => "dropped",
            UnminedDiagnosis::NonceGap { .. } => "nonce_gap",
            UnminedDiagnosis::Underpriced => "underpriced",
            UnminedDiagnosis::Queued => "queued",
            UnminedDiagnosis::Pending => "pending",
            UnminedDiagnosis::MinedSinceCheck => "mined_since_check",
            UnminedDiagnosis::Unknown => "unknown",
        }
    }

    fn reason(self) -> UnminedReason {
        match self {
            UnminedDiagnosis::Replaced => UnminedReason::Replaced,
            UnminedDiagnosis::Dropped => UnminedReason::Dropped,
            UnminedDiagnosis::NonceGap { .. } => UnminedReason::NonceGap,
            UnminedDiagnosis::Underpriced => UnminedReason::Underpriced,
            UnminedDiagnosis::Queued => UnminedReason::Queued,
            UnminedDiagnosis::Pending | UnminedDiagnosis::MinedSinceCheck | UnminedDiagnosis::Unknown => {
                UnminedReason::Unknown
            }
        }
    }

    fn message(self) -> String {
        match self {
            UnminedDiagnosis::Replaced => "Transaction was not mined: another transaction with the same nonce from \
                                           the same signer was mined instead (replaced)"
                .to_string(),
            UnminedDiagnosis::Dropped => {
                "Transaction was not mined: the RPC node no longer knows it (dropped from the mempool)".to_string()
            }
            UnminedDiagnosis::NonceGap { nonce, missing_nonce } => format!(
                "Transaction was not mined: its nonce {nonce} waits for the signer's nonce {missing_nonce}, which is \
                 neither mined nor pending (nonce gap)"
            ),
            UnminedDiagnosis::Underpriced => "Transaction timed out waiting for confirmation: the RPC node holds it \
                                              but it was signed below the current recommended fee (underpriced)"
                .to_string(),
            UnminedDiagnosis::Queued => "Transaction timed out waiting for confirmation: the RPC node holds it and it \
                                         waits behind earlier pending transactions (queued)"
                .to_string(),
            UnminedDiagnosis::Pending | UnminedDiagnosis::MinedSinceCheck | UnminedDiagnosis::Unknown => {
                "Transaction timed out waiting for confirmation".to_string()
            }
        }
    }
}

/// Classify an unmined transaction from whether the node still knows it and how its nonce
/// compares to the signer's mined and pending next nonces.
///
/// A transaction the node holds with no nonce problem is reported as `Queued` only when an
/// earlier nonce of the signer is still pending, and as `Pending` when it is first in line;
/// the caller refines either to `Underpriced` by comparing fees.
///
/// A nonce ahead of the mined one is only a gap when the pending run does not reach it:
/// with nonce 5 mined and 5, 6, 7 pending, nonce 7 is merely queued behind 5 and 6.
fn classify_unmined(known: bool, nonce: u64, mined_nonce: u64, pending_nonce: u64) -> UnminedDiagnosis {
    // Some nodes answer the pending count from the latest block only; never go below it.
    let missing_nonce = pending_nonce.max(mined_nonce);
    match (known, nonce < mined_nonce) {
        (true, true) => UnminedDiagnosis::MinedSinceCheck,
        (true, false) if nonce > mined_nonce && nonce >= missing_nonce => {
            UnminedDiagnosis::NonceGap { nonce, missing_nonce }
        }
        // Every nonce from the mined one up to this one is pending, so something waits ahead.
        (true, false) if nonce > mined_nonce => UnminedDiagnosis::Queued,
        (true, false) => UnminedDiagnosis::Pending,
        (false, true) => UnminedDiagnosis::Replaced,
        (false, false) => UnminedDiagnosis::Dropped,
    }
}

/// Lowest fees at which a replacement of a transaction signed with `signed` is accepted and
/// also meets the `recommended` fees: the signed fees raised by 12.5% (an eighth), rounded up.
/// The increase is computed on its own so the result never falls below the signed fee, and
/// saturates only when the raised fee exceeds `u128::MAX`.
pub(crate) fn min_replacement_fees(signed: FeePair, recommended: FeePair) -> FeePair {
    let bump = |value: u128| value.saturating_add(value.div_ceil(8));
    FeePair {
        max_fee_per_gas: bump(signed.max_fee_per_gas).max(recommended.max_fee_per_gas),
        max_priority_fee_per_gas: bump(signed.max_priority_fee_per_gas).max(recommended.max_priority_fee_per_gas),
    }
}

/// Fees a raw transaction was signed with; a legacy gas price counts as both fees.
pub(crate) fn signed_fee_pair(raw_tx: &[u8]) -> Option<FeePair> {
    decode_transaction_summary(raw_tx).map(|summary| FeePair {
        max_fee_per_gas: summary.max_fee_per_gas,
        max_priority_fee_per_gas: summary.max_priority_fee_per_gas.unwrap_or(summary.max_fee_per_gas),
    })
}

/// Trait for resolving a transaction target address to a Safe contract address.
///
/// The target may be a known Safe address directly, or a module address
/// associated with a Safe (used by `execTransactionFromModule`).
#[async_trait]
pub trait SafeAddressChecker: Send + Sync + std::fmt::Debug {
    /// Given a transaction target address, resolve the associated Safe address.
    ///
    /// Returns `Some(safe_address)` if the target is:
    /// - A known Safe contract address (returns itself)
    /// - A known module address associated with a Safe (returns the Safe address)
    ///
    /// Returns `None` if the target is not recognized as either.
    async fn find_safe_for_target(&self, target: &[u8; 20]) -> Result<Option<[u8; 20]>, String>;
}

/// Placeholder type used when Safe enrichment is not configured.
#[derive(Debug)]
pub struct NoSafeEnrichment;

#[async_trait]
impl ReceiptProvider for NoSafeEnrichment {
    async fn get_transaction_receipt(&self, _tx_hash: Hash) -> Result<Option<TransactionReceipt>, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }

    async fn get_transaction_receipt_logs(&self, _tx_hash: Hash) -> Result<Option<Vec<ReceiptLog>>, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }

    async fn get_revert_reason(&self, _tx_hash: Hash) -> Result<Option<String>, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }

    async fn is_transaction_known(&self, _tx_hash: Hash) -> Result<bool, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }

    async fn get_mined_nonce(&self, _address: [u8; 20]) -> Result<u64, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }

    async fn get_pending_nonce(&self, _address: [u8; 20]) -> Result<u64, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }

    async fn get_recommended_fees(&self) -> Result<RecommendedFees, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }
}

#[async_trait]
impl SafeAddressChecker for NoSafeEnrichment {
    async fn find_safe_for_target(&self, _target: &[u8; 20]) -> Result<Option<[u8; 20]>, String> {
        unreachable!("NoSafeEnrichment is behind Option::None")
    }
}

/// Errors that prevent Blokli from determining the outcome of a Safe execution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SafeExecutionInspectionError {
    #[error("failed to decode transaction target")]
    InvalidTransactionTarget,
    #[error("failed to identify Safe transaction target: {0}")]
    SafeLookup(String),
    #[error("failed to fetch Safe transaction receipt logs: {0}")]
    ReceiptLogs(String),
    #[error("Safe transaction receipt was not available after outer confirmation")]
    ReceiptMissing,
    #[error("confirmed Safe transaction did not emit an execution outcome event")]
    ExecutionEventMissing,
}

/// Configuration for the transaction monitor
#[derive(Debug, Clone)]
pub struct TransactionMonitorConfig {
    /// Interval between monitor polls
    pub poll_interval: Duration,
    /// Maximum time a submitted transaction may stay unmined before it is marked as timed out
    pub unmined_timeout: Duration,
    /// How long terminal transaction records remain queryable. `Duration::ZERO` disables TTL eviction.
    pub terminal_transaction_ttl: Duration,
    /// Maximum terminal transaction records to retain. `0` means unbounded.
    pub max_terminal_transactions: usize,
    /// Maximum time allowed for one receipt RPC request
    pub request_timeout: Duration,
    /// Maximum time allowed to determine a Safe transaction's inner outcome
    pub safe_inspection_timeout: Duration,
    /// Maximum time allowed for optional revert-reason tracing
    pub revert_reason_timeout: Duration,
    /// Maximum number of transaction checks performed concurrently
    pub max_concurrent_checks: usize,
    /// Maximum trace jobs waiting for an optional revert-reason lookup. `0` means unbounded.
    pub max_queued_trace_jobs: usize,
    /// Number of trace workers. These workers never consume receipt-monitor capacity.
    /// `0` means unbounded.
    pub max_concurrent_trace_jobs: usize,
    /// Disable optional debug tracing while retaining Safe failure publication.
    pub enable_revert_reason_tracing: bool,
    /// Expected block time, reported as the retry hint of an unmined transaction
    pub expected_block_time: Duration,
    /// Multiplier applied to the node's fee estimate to obtain the recommended fee
    pub gas_multiplier: f64,
    /// Lower bounds applied to the recommended fee
    pub gas_fee_policy: GasFeePolicy,
}

impl TransactionMonitorConfig {
    /// Rejects values that would make every check time out or stall the monitor.
    ///
    /// # Errors
    /// Returns a message naming the offending `[api.transactions]` key.
    pub fn validate(&self) -> Result<(), String> {
        let durations = [
            ("unmined_timeout", self.unmined_timeout),
            ("request_timeout", self.request_timeout),
            ("safe_inspection_timeout", self.safe_inspection_timeout),
            ("revert_reason_timeout", self.revert_reason_timeout),
        ];
        for (key, value) in durations {
            if value.is_zero() {
                return Err(format!("api.transactions.{key} must be greater than zero"));
            }
        }
        if self.max_concurrent_checks == 0 {
            return Err("api.transactions.max_concurrent_checks must be greater than zero".to_string());
        }
        Ok(())
    }
}

/// Translate a `0` limit into an effectively unbounded one.
///
/// Tokio's channel rejects a zero buffer capacity, so unbounded is expressed as the
/// largest capacity it accepts, and the semaphore is given the same value for
/// consistency. Neither preallocates, so this costs nothing until the capacity is
/// actually used.
fn unbounded_if_zero(limit: usize) -> usize {
    // Tokio semaphores and bounded channels panic above `MAX_PERMITS`.
    if limit == 0 {
        Semaphore::MAX_PERMITS
    } else {
        limit.min(Semaphore::MAX_PERMITS)
    }
}

impl Default for TransactionMonitorConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(5),
            unmined_timeout: Duration::from_secs(45), // 9 blocks on Gnosis
            terminal_transaction_ttl: Duration::from_secs(24 * 60 * 60),
            max_terminal_transactions: 10_000,
            request_timeout: Duration::from_secs(30),
            safe_inspection_timeout: Duration::from_secs(30),
            revert_reason_timeout: Duration::from_secs(30),
            max_concurrent_checks: 16,
            max_queued_trace_jobs: 128,
            max_concurrent_trace_jobs: 2,
            enable_revert_reason_tracing: true,
            expected_block_time: Duration::from_secs(5),
            gas_multiplier: 1.0,
            gas_fee_policy: GasFeePolicy::default(),
        }
    }
}

/// Background monitor for tracking transaction confirmations
pub struct TransactionMonitor<R: ReceiptProvider, S: SafeAddressChecker> {
    transaction_store: Arc<TransactionStore>,
    receipt_provider: Arc<R>,
    safe_checker: Option<Arc<S>>,
    config: TransactionMonitorConfig,
    trace_jobs: mpsc::Sender<TraceJob>,
    schedule: CheckSchedule,
}

/// Age step after which the check interval of a pending transaction doubles.
const BACKOFF_AGE_STEP: Duration = Duration::from_secs(30);
/// Longest interval between two checks of a pending transaction caused by its age alone.
const MAX_BACKOFF_INTERVAL: Duration = Duration::from_secs(30);
/// Upper bound for receipt checks per second issued by the monitor, however many transactions are in flight.
///
/// The check interval of every record is stretched to at least `in_flight / MAX_CHECKS_PER_SEC`. With the default
/// 5 s poll interval this only takes effect above 200 in-flight transactions. The limit is below the ceiling of
/// the former fixed per-check sleep (16 slots / (100 ms + RTT)) for round trips up to about 300 ms, so removing the
/// sleep does not raise the monitor's RPC load.
const MAX_CHECKS_PER_SEC: u32 = 40;

/// Time between two checks of a pending transaction.
///
/// The interval starts at `poll_interval` and doubles every [`BACKOFF_AGE_STEP`] of age, capped at
/// [`MAX_BACKOFF_INTERVAL`] (or `poll_interval` if that is larger). It is then stretched so that `in_flight`
/// transactions cannot produce more than [`MAX_CHECKS_PER_SEC`] checks per second.
fn check_interval(poll_interval: Duration, age: Duration, in_flight: usize) -> Duration {
    let doublings = u32::try_from(age.as_secs() / BACKOFF_AGE_STEP.as_secs()).unwrap_or(u32::MAX);
    let cap = MAX_BACKOFF_INTERVAL.max(poll_interval);
    let aged = poll_interval
        .checked_mul(2u32.saturating_pow(doublings.min(16)))
        .map_or(cap, |interval| interval.min(cap));
    let load_floor = Duration::from_secs_f64(in_flight as f64 / f64::from(MAX_CHECKS_PER_SEC));
    aged.max(load_floor)
}

/// Next-check times of pending transactions, kept outside the transaction store.
#[derive(Debug, Default)]
struct CheckSchedule {
    due: Mutex<HashMap<uuid::Uuid, Instant>>,
}

impl CheckSchedule {
    /// Drops entries of records that are no longer pending, then returns the records that are due at `now` and
    /// schedules their next check. Records that were never seen are due immediately.
    fn take_due(
        &self,
        pending: Vec<crate::transaction_store::TransactionRecord>,
        poll_interval: Duration,
        now: Instant,
    ) -> Vec<crate::transaction_store::TransactionRecord> {
        let in_flight = pending.len();
        let now_utc = chrono::Utc::now();
        let mut due = self.due.lock().unwrap_or_else(PoisonError::into_inner);

        let pending_ids: HashSet<uuid::Uuid> = pending.iter().map(|record| record.id).collect();
        due.retain(|id, _| pending_ids.contains(id));

        pending
            .into_iter()
            .filter(|record| {
                if due.get(&record.id).is_some_and(|next| *next > now) {
                    return false;
                }
                let age = now_utc
                    .signed_duration_since(record.timeout_clock_start())
                    .to_std()
                    .unwrap_or_default();
                due.insert(record.id, now + check_interval(poll_interval, age, in_flight));
                true
            })
            .collect()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.due.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

#[derive(Debug, Clone)]
struct TraceJob {
    id: uuid::Uuid,
    tx_hash: Hash,
}

impl<R: ReceiptProvider, S: SafeAddressChecker> std::fmt::Debug for TransactionMonitor<R, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionMonitor")
            .field("config", &self.config)
            .field("safe_checker", &self.safe_checker)
            .finish_non_exhaustive()
    }
}

impl<R: ReceiptProvider + 'static, S: SafeAddressChecker> TransactionMonitor<R, S> {
    /// Create a new transaction monitor
    pub fn new(
        transaction_store: Arc<TransactionStore>,
        receipt_provider: R,
        config: TransactionMonitorConfig,
        safe_checker: Option<Arc<S>>,
    ) -> Self {
        let (trace_jobs, mut trace_rx) = mpsc::channel::<TraceJob>(unbounded_if_zero(config.max_queued_trace_jobs));
        if config.enable_revert_reason_tracing {
            let provider = Arc::new(receipt_provider);
            let trace_provider = provider.clone();
            let store = transaction_store.clone();
            let trace_timeout = config.revert_reason_timeout;
            let permits = Arc::new(Semaphore::new(unbounded_if_zero(config.max_concurrent_trace_jobs)));
            tokio::spawn(async move {
                while let Some(job) = trace_rx.recv().await {
                    let Ok(permit) = permits.clone().acquire_owned().await else {
                        break;
                    };
                    let provider = trace_provider.clone();
                    let store = store.clone();
                    tokio::spawn(async move {
                        let started = Instant::now();
                        match timeout(trace_timeout, provider.get_revert_reason(job.tx_hash)).await {
                            Ok(Ok(reason)) => {
                                if let Some(reason) = reason {
                                    let _ = store.update_safe_revert_reason(job.id, reason);
                                }
                            }
                            Ok(Err(error)) => {
                                record_trace_failure();
                                warn!(id = %job.id, tx_hash = %job.tx_hash, %error, "Failed to enrich Safe failure");
                            }
                            Err(_) => {
                                record_trace_timeout();
                                warn!(id = %job.id, tx_hash = %job.tx_hash, "Safe failure trace timed out");
                            }
                        }
                        debug!(id = %job.id, elapsed = ?started.elapsed(), "Safe failure trace job completed");
                        drop(permit);
                    });
                }
            });
            Self {
                transaction_store,
                receipt_provider: provider,
                safe_checker,
                config,
                trace_jobs,
                schedule: CheckSchedule::default(),
            }
        } else {
            Self {
                transaction_store,
                receipt_provider: Arc::new(receipt_provider),
                safe_checker,
                config,
                trace_jobs,
                schedule: CheckSchedule::default(),
            }
        }
    }

    /// Start the background monitoring loop
    ///
    /// This runs continuously until cancelled, checking submitted transactions
    /// for confirmation status.
    pub async fn start(self: Arc<Self>) {
        info!("Starting transaction monitor");

        loop {
            if let Err(e) = self.poll_once().await {
                error!("Error in transaction monitor poll: {}", e);
            }

            sleep(self.config.poll_interval).await;
        }
    }

    /// Perform a single poll: check the submitted transactions that are due
    async fn poll_once(&self) -> Result<(), String> {
        let submitted = self.transaction_store.list_submitted_fair();
        let total = submitted.len();
        let submitted = self
            .schedule
            .take_due(submitted, self.config.poll_interval, Instant::now());

        debug!(total, due = submitted.len(), "Polling submitted transactions");

        stream::iter(submitted)
            .for_each_concurrent(self.config.max_concurrent_checks.max(1), |record| async move {
                self.check_transaction(record).await;
            })
            .await;

        let evicted = self.transaction_store.evict_terminal_records(
            self.config.terminal_transaction_ttl,
            self.config.max_terminal_transactions,
        );
        if evicted > 0 {
            debug!(evicted, "Evicted terminal transaction records");
        }

        Ok(())
    }

    async fn check_transaction(&self, record: crate::transaction_store::TransactionRecord) {
        let tx_hash = record.transaction_hash;
        let receipt = timeout(
            self.config.request_timeout,
            self.receipt_provider.get_transaction_receipt(tx_hash),
        )
        .await;

        match receipt {
            Ok(Ok(Some(receipt))) if receipt.success => {
                info!(id = %record.id, tx_hash = %tx_hash, "Outer transaction confirmed");

                // A successful outer receipt is not sufficient for Safe transactions: the
                // inner execution outcome must be known before notifying the client.
                let safe_execution = match timeout(
                    self.config.safe_inspection_timeout,
                    self.try_inspect_safe_execution(&record, &receipt.logs),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(SafeExecutionInspectionError::InvalidTransactionTarget)) => {
                        warn!(
                            id = %record.id,
                            tx_hash = %tx_hash,
                            "Failed to decode transaction target; confirming without Safe execution inspection"
                        );
                        None
                    }
                    Ok(Err(error)) => {
                        record_safe_inspection_retry();
                        warn!(
                            id = %record.id,
                            tx_hash = %tx_hash,
                            %error,
                            "Could not determine Safe execution outcome; leaving transaction submitted for retry"
                        );
                        return;
                    }
                    Err(_) => {
                        record_safe_inspection_retry();
                        warn!(
                            id = %record.id,
                            tx_hash = %tx_hash,
                            timeout = ?self.config.safe_inspection_timeout,
                            "Safe execution inspection timed out; leaving transaction submitted for retry"
                        );
                        return;
                    }
                };

                let safe_failure = safe_execution.as_ref().is_some_and(|result| !result.success);

                if let Err(e) = self
                    .transaction_store
                    .confirm_with_safe_execution(record.id, safe_execution.clone())
                {
                    error!(id = %record.id, tx_hash = %tx_hash, error = %e, "Failed to confirm transaction");
                } else if let Some(result) = safe_execution.as_ref() {
                    record_safe_execution(result.success);
                    if safe_failure && self.config.enable_revert_reason_tracing {
                        match self.trace_jobs.try_send(TraceJob { id: record.id, tx_hash }) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => {
                                record_trace_queue_saturated();
                                warn!(id = %record.id, "Safe failure trace queue is full; skipping optional enrichment");
                            }
                            Err(TrySendError::Closed(_)) => {
                                warn!(id = %record.id, "Safe failure trace worker is not running; skipping optional enrichment");
                            }
                        }
                    }
                }
            }
            Ok(Ok(Some(_))) => {
                warn!(id = %record.id, tx_hash = %tx_hash, "Transaction reverted");
                if let Err(e) = self.transaction_store.update_status(
                    record.id,
                    TransactionStatus::Reverted,
                    Some("Transaction reverted on-chain".to_string()),
                ) {
                    error!(
                        id = %record.id,
                        tx_hash = %tx_hash,
                        error = %e,
                        "Failed to update transaction status to Reverted"
                    );
                }
            }
            Ok(Ok(None)) => {
                let elapsed = chrono::Utc::now().signed_duration_since(record.timeout_clock_start());
                if elapsed.to_std().ok() > Some(self.config.unmined_timeout) {
                    let (diagnosis, recommended_fees) = self.diagnose_unmined(&record).await;
                    if diagnosis == UnminedDiagnosis::MinedSinceCheck {
                        debug!(id = %record.id, tx_hash = %tx_hash, "Transaction mined since the receipt lookup");
                        return;
                    }
                    warn!(
                        id = %record.id,
                        tx_hash = %tx_hash,
                        diagnosis = diagnosis.label(),
                        "Transaction timed out: {}",
                        diagnosis.message()
                    );
                    match self.transaction_store.mark_timeout_if_unchanged(
                        record.id,
                        record.resume_generation,
                        Some(diagnosis.message()),
                        Some(self.build_diagnosis(&record, diagnosis, recommended_fees)),
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            debug!(
                                id = %record.id,
                                tx_hash = %tx_hash,
                                "Transaction was resubmitted during the check; skipping the timeout"
                            );
                        }
                        Err(e) => {
                            error!(
                                id = %record.id,
                                tx_hash = %tx_hash,
                                error = %e,
                                "Failed to update transaction status to Timeout"
                            );
                        }
                    }
                } else {
                    debug!(id = %record.id, tx_hash = %tx_hash, "Transaction still pending");
                }
            }
            Ok(Err(e)) => {
                error!(id = %record.id, tx_hash = %tx_hash, error = %e, "Error checking transaction");
            }
            Err(_) => {
                error!(
                    id = %record.id,
                    tx_hash = %tx_hash,
                    timeout = ?self.config.request_timeout,
                    "Timed out while checking transaction receipt"
                );
            }
        }
    }

    async fn try_inspect_safe_execution(
        &self,
        record: &crate::transaction_store::TransactionRecord,
        logs: &[ReceiptLog],
    ) -> Result<Option<SafeExecutionResult>, SafeExecutionInspectionError> {
        let Some(safe_checker) = self.safe_checker.as_ref() else {
            return Ok(None);
        };
        inspect_safe_execution_logs_for_record(record, safe_checker.as_ref(), logs).await
    }

    /// Explain why a timed-out transaction was not mined, from the node's view of the
    /// transaction and of the signer's nonce. Any lookup failure yields `Unknown`.
    ///
    /// Also returns the recommended fees, when they could be fetched. `Unknown` carries no fees. They tell an
    /// underpriced transaction from a queued one and give a client the fee to resubmit with.
    async fn diagnose_unmined(
        &self,
        record: &crate::transaction_store::TransactionRecord,
    ) -> (UnminedDiagnosis, Option<RecommendedFees>) {
        let Some((signer, nonce)) = decode_transaction_signer_and_nonce(&record.raw_transaction) else {
            return (UnminedDiagnosis::Unknown, None);
        };

        let known = timeout(
            self.config.request_timeout,
            self.receipt_provider.is_transaction_known(record.transaction_hash),
        );
        let mined_nonce = timeout(
            self.config.request_timeout,
            self.receipt_provider.get_mined_nonce(signer),
        );
        let pending_nonce = timeout(
            self.config.request_timeout,
            self.receipt_provider.get_pending_nonce(signer),
        );

        let diagnosis = match tokio::join!(known, mined_nonce, pending_nonce) {
            (Ok(Ok(known)), Ok(Ok(mined_nonce)), Ok(Ok(pending_nonce))) => {
                classify_unmined(known, nonce, mined_nonce, pending_nonce)
            }
            (known, mined_nonce, pending_nonce) => {
                debug!(
                    id = %record.id,
                    tx_hash = %record.transaction_hash,
                    ?known,
                    ?mined_nonce,
                    ?pending_nonce,
                    "Could not diagnose why the transaction was not mined"
                );
                return (UnminedDiagnosis::Unknown, None);
            }
        };

        if diagnosis == UnminedDiagnosis::MinedSinceCheck {
            return (diagnosis, None);
        }
        let recommended = match timeout(
            self.config.request_timeout,
            self.receipt_provider.get_recommended_fees(),
        )
        .await
        {
            Ok(Ok(recommended)) => Some(recommended),
            failure => {
                warn!(
                    id = %record.id,
                    tx_hash = %record.transaction_hash,
                    ?failure,
                    "Could not fetch the recommended fee for the unmined transaction"
                );
                None
            }
        };

        let underpriced = matches!(diagnosis, UnminedDiagnosis::Queued | UnminedDiagnosis::Pending)
            && signed_fee_pair(&record.raw_transaction)
                .zip(recommended)
                .is_some_and(|(signed, recommended)| {
                    signed.max_fee_per_gas < recommended.max_fee_per_gas
                        || signed.max_priority_fee_per_gas < recommended.max_priority_fee_per_gas
                });
        if underpriced {
            (UnminedDiagnosis::Underpriced, recommended)
        } else {
            (diagnosis, recommended)
        }
    }

    /// Assemble the structured diagnosis stored with a timed-out transaction.
    fn build_diagnosis(
        &self,
        record: &crate::transaction_store::TransactionRecord,
        diagnosis: UnminedDiagnosis,
        recommended: Option<RecommendedFees>,
    ) -> TransactionDiagnosis {
        let signed_fees = signed_fee_pair(&record.raw_transaction);
        let recommended_fees = recommended.map(|fees| FeePair {
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
        });
        TransactionDiagnosis {
            reason: diagnosis.reason(),
            signed_fees,
            recommended_fees,
            min_replacement_fees: signed_fees
                .zip(recommended_fees)
                .map(|(signed, recommended)| min_replacement_fees(signed, recommended)),
            retry_after: self.config.expected_block_time,
        }
    }

    #[cfg(test)]
    async fn try_enrich_safe_execution(
        &self,
        record: &crate::transaction_store::TransactionRecord,
    ) -> Option<SafeExecutionResult> {
        let safe_checker = self.safe_checker.as_ref()?;
        enrich_safe_execution(
            record,
            self.receipt_provider.as_ref(),
            safe_checker.as_ref(),
            self.config.enable_revert_reason_tracing,
        )
        .await
    }
}

/// Determine the mandatory inner execution outcome for a confirmed Safe transaction.
///
/// `Ok(None)` means the transaction does not target a known Safe or module. A known
/// Safe target must produce an execution outcome event; missing data is returned as
/// an error so callers do not report an unverified success.
pub async fn inspect_safe_execution(
    record: &crate::transaction_store::TransactionRecord,
    receipt_provider: &(impl ReceiptProvider + ?Sized),
    safe_checker: &(impl SafeAddressChecker + ?Sized),
) -> Result<Option<SafeExecutionResult>, SafeExecutionInspectionError> {
    let to_addr = decode_transaction_to_address(&record.raw_transaction)
        .ok_or(SafeExecutionInspectionError::InvalidTransactionTarget)?;
    let Some(safe_address) = safe_checker
        .find_safe_for_target(&to_addr)
        .await
        .map_err(SafeExecutionInspectionError::SafeLookup)?
    else {
        return Ok(None);
    };

    debug!(id = %record.id, "Transaction targets a known Safe; inspecting execution logs");

    let logs = receipt_provider
        .get_transaction_receipt_logs(record.transaction_hash)
        .await
        .map_err(SafeExecutionInspectionError::ReceiptLogs)?
        .ok_or(SafeExecutionInspectionError::ReceiptMissing)?;
    let result =
        inspect_safe_execution_logs(&safe_address, &logs).ok_or(SafeExecutionInspectionError::ExecutionEventMissing)?;

    info!(
        id = %record.id,
        success = result.success,
        safe_tx_hash = ?result.safe_tx_hash,
        "Safe execution outcome determined"
    );
    Ok(Some(result))
}

/// Decode a Safe outcome from receipt logs which have already been fetched by
/// the monitor. This keeps Safe inspection and outer receipt status atomic from
/// the client's point of view and prevents a second receipt RPC request.
async fn inspect_safe_execution_logs_for_record(
    record: &crate::transaction_store::TransactionRecord,
    safe_checker: &(impl SafeAddressChecker + ?Sized),
    logs: &[ReceiptLog],
) -> Result<Option<SafeExecutionResult>, SafeExecutionInspectionError> {
    let to_addr = decode_transaction_to_address(&record.raw_transaction)
        .ok_or(SafeExecutionInspectionError::InvalidTransactionTarget)?;
    let Some(safe_address) = safe_checker
        .find_safe_for_target(&to_addr)
        .await
        .map_err(SafeExecutionInspectionError::SafeLookup)?
    else {
        return Ok(None);
    };
    inspect_safe_execution_logs(&safe_address, logs)
        .map(Some)
        .ok_or(SafeExecutionInspectionError::ExecutionEventMissing)
}

/// Attempt to extract Safe execution results for a confirmed transaction.
///
/// Decodes the raw transaction to extract the `to` address, checks if it is a
/// known Safe contract, and if so, fetches receipt logs to find
/// ExecutionSuccess/ExecutionFailure events.
///
/// Returns `Some(result)` if the transaction targets a known Safe and an
/// execution event was found, `None` otherwise.
///
/// This is a free function so it can be called from both the background
/// [`TransactionMonitor`] and the synchronous execution path.
pub async fn enrich_safe_execution(
    record: &crate::transaction_store::TransactionRecord,
    receipt_provider: &(impl ReceiptProvider + ?Sized),
    safe_checker: &(impl SafeAddressChecker + ?Sized),
    enable_revert_reason_tracing: bool,
) -> Option<SafeExecutionResult> {
    let mut result = match inspect_safe_execution(record, receipt_provider, safe_checker).await {
        Ok(result) => result,
        Err(error) => {
            warn!(id = %record.id, %error, "Failed to inspect Safe execution");
            return None;
        }
    };

    if let Some(safe_result) = result.as_mut() {
        if !safe_result.success && enable_revert_reason_tracing {
            safe_result.revert_reason = match receipt_provider.get_revert_reason(record.transaction_hash).await {
                Ok(reason) => reason,
                Err(error) => {
                    record_trace_failure();
                    warn!(id = %record.id, %error, "Failed to trace Safe failure");
                    None
                }
            };
        }
    }

    result
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]
mod tests {
    use std::{
        future::pending,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use alloy_sol_types::SolEvent;
    use chrono::{DateTime, Utc};
    use dashmap::DashMap;
    use hopr_bindings::exports::alloy::{
        consensus::{SignableTransaction, TxEip1559, TxLegacy},
        eips::eip2718::Encodable2718,
        primitives::{Address as AlloyAddress, TxKind, U256},
        signers::{Signer, local::PrivateKeySigner},
    };
    use uuid::Uuid;

    use super::*;
    use crate::{
        safe_execution::{ExecutionFailure, ExecutionFromModuleSuccess, ExecutionSuccess},
        transaction_store::TransactionRecord,
    };

    /// Receipt lookup result of the mock: `Ok(Some(logs))` found, `Ok(None)` pending, `Err` RPC error.
    type ReceiptLogsResult = Result<Option<Vec<ReceiptLog>>, String>;

    const TEST_UUID: Uuid = Uuid::from_bytes([
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10,
    ]);

    fn test_timestamp() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn test_tx_hash() -> Hash {
        Hash::from([0xABu8; 32])
    }

    // Mock receipt provider for testing with configurable statuses and logs
    struct MockReceiptProvider {
        // Map from tx_hash to status (Some(true) = confirmed, Some(false) = reverted, None = pending)
        statuses: Arc<DashMap<Hash, Option<bool>>>,
        // Map from tx_hash to receipt logs (or error).
        // Some(Ok(logs)) = receipt found with logs, Some(Err(..)) = RPC error, None = pending
        receipt_logs: Arc<DashMap<Hash, ReceiptLogsResult>>,
        // Map from tx_hash to revert reason result
        revert_reasons: Arc<DashMap<Hash, Result<Option<String>, String>>>,
        // Transactions whose revert-reason trace never completes
        hanging_revert_reasons: Arc<DashMap<Hash, ()>>,
        // Transactions whose receipt lookup never completes
        hanging_statuses: Arc<DashMap<Hash, ()>>,
        // Transactions the node still knows (absent = unknown to the node)
        known_transactions: Arc<DashMap<Hash, ()>>,
        // Next nonce per signer (absent = 0)
        mined_nonces: Arc<DashMap<[u8; 20], u64>>,
        // Next nonce per signer including the mempool (absent = mined nonce)
        pending_nonces: Arc<DashMap<[u8; 20], u64>>,
        // Fee recommendation (absent = the estimate is unavailable)
        recommended_fees: Arc<DashMap<(), RecommendedFees>>,
        // Record resumed by a resubmission while the diagnosis runs
        resume_during_diagnosis: Arc<DashMap<(), (Arc<TransactionStore>, Uuid)>>,
        receipt_calls: Arc<AtomicUsize>,
        // Artificial latency of every receipt lookup
        receipt_latency: Duration,
    }

    impl MockReceiptProvider {
        fn new() -> Self {
            Self {
                statuses: Arc::new(DashMap::new()),
                receipt_logs: Arc::new(DashMap::new()),
                revert_reasons: Arc::new(DashMap::new()),
                hanging_revert_reasons: Arc::new(DashMap::new()),
                hanging_statuses: Arc::new(DashMap::new()),
                known_transactions: Arc::new(DashMap::new()),
                mined_nonces: Arc::new(DashMap::new()),
                pending_nonces: Arc::new(DashMap::new()),
                recommended_fees: Arc::new(DashMap::new()),
                resume_during_diagnosis: Arc::new(DashMap::new()),
                receipt_calls: Arc::new(AtomicUsize::new(0)),
                receipt_latency: Duration::ZERO,
            }
        }

        fn with_receipt_latency(mut self, latency: Duration) -> Self {
            self.receipt_latency = latency;
            self
        }

        fn set_known(&self, tx_hash: Hash) {
            self.known_transactions.insert(tx_hash, ());
        }

        fn set_mined_nonce(&self, address: [u8; 20], nonce: u64) {
            self.mined_nonces.insert(address, nonce);
        }

        fn set_recommended_fees(&self, max_fee_per_gas: u128, max_priority_fee_per_gas: u128) {
            self.recommended_fees.insert(
                (),
                RecommendedFees {
                    max_fee_per_gas,
                    max_priority_fee_per_gas,
                },
            );
        }

        fn set_pending_nonce(&self, address: [u8; 20], nonce: u64) {
            self.pending_nonces.insert(address, nonce);
        }

        fn set_status(&self, tx_hash: Hash, status: Option<bool>) {
            self.statuses.insert(tx_hash, status);
        }

        fn set_status_hanging(&self, tx_hash: Hash) {
            self.hanging_statuses.insert(tx_hash, ());
        }

        fn set_receipt_logs(&self, tx_hash: Hash, logs: Vec<ReceiptLog>) {
            self.receipt_logs.insert(tx_hash, Ok(Some(logs)));
        }

        fn set_receipt_logs_error(&self, tx_hash: Hash, error: String) {
            self.receipt_logs.insert(tx_hash, Err(error));
        }

        fn set_revert_reason(&self, tx_hash: Hash, reason: Result<Option<String>, String>) {
            self.revert_reasons.insert(tx_hash, reason);
        }

        fn set_revert_reason_hanging(&self, tx_hash: Hash) {
            self.hanging_revert_reasons.insert(tx_hash, ());
        }

        fn receipt_call_counter(&self) -> Arc<AtomicUsize> {
            self.receipt_calls.clone()
        }

        fn receipt_call_count(&self) -> usize {
            self.receipt_calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl ReceiptProvider for MockReceiptProvider {
        async fn get_transaction_receipt(&self, tx_hash: Hash) -> Result<Option<TransactionReceipt>, String> {
            self.receipt_calls.fetch_add(1, Ordering::Relaxed);
            if !self.receipt_latency.is_zero() {
                sleep(self.receipt_latency).await;
            }
            if self.hanging_statuses.contains_key(&tx_hash) {
                return pending().await;
            }
            let Some(Some(success)) = self.statuses.get(&tx_hash).map(|entry| *entry.value()) else {
                return Ok(None);
            };
            let logs = match self.receipt_logs.get(&tx_hash) {
                Some(entry) => entry.value().clone()?,
                None => None,
            }
            .unwrap_or_default();
            Ok(Some(TransactionReceipt { success, logs }))
        }

        async fn get_transaction_receipt_logs(&self, tx_hash: Hash) -> Result<Option<Vec<ReceiptLog>>, String> {
            match self.receipt_logs.get(&tx_hash) {
                Some(entry) => entry.value().clone(),
                // No entry configured: receipt not found (pending)
                None => Ok(None),
            }
        }

        async fn get_revert_reason(&self, tx_hash: Hash) -> Result<Option<String>, String> {
            if self.hanging_revert_reasons.contains_key(&tx_hash) {
                return pending().await;
            }
            match self.revert_reasons.get(&tx_hash) {
                Some(entry) => entry.value().clone(),
                None => Ok(None),
            }
        }

        async fn is_transaction_known(&self, tx_hash: Hash) -> Result<bool, String> {
            Ok(self.known_transactions.contains_key(&tx_hash))
        }

        async fn get_mined_nonce(&self, address: [u8; 20]) -> Result<u64, String> {
            Ok(self.mined_nonces.get(&address).map(|entry| *entry.value()).unwrap_or(0))
        }

        async fn get_pending_nonce(&self, address: [u8; 20]) -> Result<u64, String> {
            match self.pending_nonces.get(&address) {
                Some(entry) => Ok(*entry.value()),
                None => self.get_mined_nonce(address).await,
            }
        }

        async fn get_recommended_fees(&self) -> Result<RecommendedFees, String> {
            if let Some(entry) = self.resume_during_diagnosis.get(&()) {
                let (store, id) = entry.value();
                // Another timeout and an identical resubmission land while the diagnosis runs.
                store
                    .update_status_with_diagnosis(*id, TransactionStatus::Timeout, None, None)
                    .unwrap();
                store.resume_tracking(*id).unwrap();
            }
            self.recommended_fees
                .get(&())
                .map(|entry| *entry.value())
                .ok_or_else(|| "no fee estimate".to_string())
        }
    }

    // Mock Safe address checker for testing.
    // Maps known Safe addresses to themselves, and module addresses to their Safe addresses.
    #[derive(Debug)]
    struct MockSafeAddressChecker {
        /// Safe address -> () (direct safe lookup)
        known_safes: Arc<DashMap<[u8; 20], ()>>,
        /// Module address -> Safe address (module-to-safe mapping)
        module_to_safe: Arc<DashMap<[u8; 20], [u8; 20]>>,
    }

    impl MockSafeAddressChecker {
        fn new() -> Self {
            Self {
                known_safes: Arc::new(DashMap::new()),
                module_to_safe: Arc::new(DashMap::new()),
            }
        }

        fn add_safe(&self, address: [u8; 20]) {
            self.known_safes.insert(address, ());
        }

        fn add_module(&self, module_address: [u8; 20], safe_address: [u8; 20]) {
            self.module_to_safe.insert(module_address, safe_address);
        }
    }

    #[async_trait]
    impl SafeAddressChecker for MockSafeAddressChecker {
        async fn find_safe_for_target(&self, target: &[u8; 20]) -> Result<Option<[u8; 20]>, String> {
            // Check if target is a known Safe address
            if self.known_safes.contains_key(target) {
                return Ok(Some(*target));
            }
            // Check if target is a known module address
            Ok(self.module_to_safe.get(target).map(|entry| *entry.value()))
        }
    }

    #[derive(Debug)]
    struct HangingSafeAddressChecker;

    #[async_trait]
    impl SafeAddressChecker for HangingSafeAddressChecker {
        async fn find_safe_for_target(&self, _target: &[u8; 20]) -> Result<Option<[u8; 20]>, String> {
            pending().await
        }
    }

    /// Create a raw signed transaction targeting a specific address
    async fn create_raw_tx_to(target: &[u8; 20]) -> Vec<u8> {
        create_raw_tx_with_nonce(target, 0).await
    }

    /// Create a raw signed transaction targeting a specific address with a given nonce
    async fn create_raw_tx_with_nonce(target: &[u8; 20], nonce: u64) -> Vec<u8> {
        create_raw_tx_with_gas_price(target, nonce, 1_000_000_000).await
    }

    /// Create a raw signed EIP-1559 transaction with the given fees
    async fn create_raw_eip1559_tx(target: &[u8; 20], max_fee: u128, priority_fee: u128) -> Vec<u8> {
        let signer = PrivateKeySigner::random();
        let tx = TxEip1559 {
            chain_id: 1,
            nonce: 0,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: priority_fee,
            gas_limit: 21_000,
            to: TxKind::Call(AlloyAddress::from_slice(target)),
            value: U256::ZERO,
            ..Default::default()
        };

        let signature = signer.sign_hash(&tx.signature_hash()).await.expect("signing failed");
        let mut encoded = Vec::new();
        tx.into_signed(signature).encode_2718(&mut encoded);
        encoded
    }

    /// Create a raw signed legacy transaction with the given gas price
    async fn create_raw_tx_with_gas_price(target: &[u8; 20], nonce: u64, gas_price: u128) -> Vec<u8> {
        let signer = PrivateKeySigner::random();
        let tx = TxLegacy {
            chain_id: Some(1),
            nonce,
            gas_price,
            gas_limit: 21_000,
            to: TxKind::Call(AlloyAddress::from_slice(target)),
            value: U256::ZERO,
            input: Default::default(),
        };

        let tx_hash = tx.signature_hash();
        let signature = signer.sign_hash(&tx_hash).await.expect("signing failed");
        let signed_tx = tx.into_signed(signature);

        let mut encoded = Vec::new();
        signed_tx.encode_2718(&mut encoded);
        encoded
    }

    fn submitted_record(id: u128, age: Duration) -> TransactionRecord {
        TransactionRecord {
            id: Uuid::from_u128(id),
            raw_transaction: vec![0x01],
            transaction_hash: Hash::from(
                Uuid::from_u128(id)
                    .as_u128()
                    .to_be_bytes()
                    .repeat(2)
                    .try_into()
                    .unwrap_or([0u8; 32]),
            ),
            status: TransactionStatus::Submitted,
            submitted_at: Utc::now() - chrono::Duration::from_std(age).unwrap(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        }
    }

    const POLL: Duration = Duration::from_secs(5);

    #[test]
    fn check_interval_backs_off_with_age_and_is_capped() {
        let intervals: Vec<u64> = [0u64, 29, 30, 59, 60, 90, 600, 100_000]
            .iter()
            .map(|age| check_interval(POLL, Duration::from_secs(*age), 1).as_secs())
            .collect();
        insta::assert_yaml_snapshot!(intervals);
    }

    #[test]
    fn check_interval_cap_never_below_poll_interval() {
        let poll = Duration::from_secs(60);
        assert_eq!(check_interval(poll, Duration::ZERO, 1), poll);
        assert_eq!(check_interval(poll, Duration::from_secs(3600), 1), poll);
    }

    #[test]
    fn check_interval_scales_with_in_flight_count() {
        let intervals: Vec<f64> = [1usize, 200, 201, 500, 1024]
            .iter()
            .map(|n| check_interval(POLL, Duration::ZERO, *n).as_secs_f64())
            .collect();
        insta::assert_yaml_snapshot!(intervals);
    }

    #[tokio::test(start_paused = true)]
    async fn schedule_selects_only_due_records() {
        let schedule = CheckSchedule::default();
        let records = vec![submitted_record(1, Duration::ZERO), submitted_record(2, Duration::ZERO)];
        let now = Instant::now();

        // Unknown records are due immediately.
        assert_eq!(schedule.take_due(records.clone(), POLL, now).len(), 2);
        // Right after, nothing is due.
        assert!(schedule.take_due(records.clone(), POLL, now).is_empty());
        assert!(
            schedule
                .take_due(records.clone(), POLL, now + POLL - Duration::from_millis(1))
                .is_empty()
        );
        // At the due time both are due again.
        assert_eq!(schedule.take_due(records.clone(), POLL, now + POLL).len(), 2);

        // A record first seen later is due immediately while the others are not.
        let mut with_new = records;
        with_new.push(submitted_record(3, Duration::ZERO));
        let due: Vec<Uuid> = schedule
            .take_due(with_new, POLL, now + POLL + Duration::from_secs(1))
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(due, vec![Uuid::from_u128(3)]);
    }

    #[tokio::test(start_paused = true)]
    async fn schedule_backs_off_older_records() {
        let schedule = CheckSchedule::default();
        let young = submitted_record(1, Duration::ZERO);
        let old = submitted_record(2, Duration::from_secs(600));
        let now = Instant::now();
        let records = vec![young, old];

        assert_eq!(schedule.take_due(records.clone(), POLL, now).len(), 2);
        let due: Vec<Uuid> = schedule
            .take_due(records.clone(), POLL, now + POLL)
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(due, vec![Uuid::from_u128(1)]);
        // The old record waits for the 30 s cap.
        let due: Vec<Uuid> = schedule
            .take_due(records, POLL, now + MAX_BACKOFF_INTERVAL)
            .iter()
            .map(|r| r.id)
            .collect();
        assert!(due.contains(&Uuid::from_u128(2)));
    }

    #[tokio::test(start_paused = true)]
    async fn schedule_prunes_departed_records() {
        let schedule = CheckSchedule::default();
        let records: Vec<TransactionRecord> = (1..=10).map(|id| submitted_record(id, Duration::ZERO)).collect();
        let now = Instant::now();

        schedule.take_due(records.clone(), POLL, now);
        assert_eq!(schedule.len(), 10);

        schedule.take_due(records[..3].to_vec(), POLL, now);
        assert_eq!(schedule.len(), 3);

        schedule.take_due(Vec::new(), POLL, now);
        assert_eq!(schedule.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_once_does_not_recheck_records_that_are_not_due() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();
        let calls = provider.receipt_call_counter();
        store.insert(submitted_record(1, Duration::ZERO)).unwrap();
        let monitor = create_monitor(store.clone(), provider);

        monitor.poll_once().await.unwrap();
        monitor.poll_once().await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        tokio::time::advance(POLL).await;
        monitor.poll_once().await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_once_prunes_schedule_for_confirmed_records() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();
        let record = submitted_record(1, Duration::ZERO);
        provider.set_status(record.transaction_hash, Some(true));
        store.insert(record).unwrap();
        let monitor = create_monitor(store.clone(), provider);

        monitor.poll_once().await.unwrap();
        assert_eq!(
            store.get(Uuid::from_u128(1)).unwrap().status,
            TransactionStatus::Confirmed
        );
        assert_eq!(monitor.schedule.len(), 1);

        tokio::time::advance(POLL).await;
        monitor.poll_once().await.unwrap();
        assert_eq!(monitor.schedule.len(), 0);
    }

    /// Scenario from #642: 1024 submitted transactions behind a 200 ms receipt provider.
    ///
    /// One receipt becomes available mid-run; it must be noticed within the bounded delay, and the monitor must not
    /// issue more receipt calls than the former implementation (fixed 100 ms sleep per check, 16 concurrent checks).
    #[tokio::test(start_paused = true)]
    async fn many_submitted_records_are_confirmed_within_bounded_delay_at_bounded_load() {
        const RECORDS: u128 = 1024;
        const LATENCY: Duration = Duration::from_millis(200);
        const WINDOW: Duration = Duration::from_secs(120);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new().with_receipt_latency(LATENCY);
        let calls = provider.receipt_call_counter();
        let statuses = provider.statuses.clone();
        let mut watched_hash = Hash::default();
        for id in 1..=RECORDS {
            let record = submitted_record(id, Duration::ZERO);
            if id == RECORDS / 2 {
                watched_hash = record.transaction_hash;
            }
            store.insert(record).unwrap();
        }

        let monitor = Arc::new(TransactionMonitor::new(
            store.clone(),
            provider,
            TransactionMonitorConfig::default(),
            None::<Arc<NoSafeEnrichment>>,
        ));
        let task = tokio::spawn(monitor.clone().start());

        // Let the first full round finish, then make the receipt available.
        sleep(Duration::from_secs(40)).await;
        statuses.insert(watched_hash, Some(true));
        let available_at = Instant::now();

        let watched_id = Uuid::from_u128(RECORDS / 2);
        let noticed_after = loop {
            if store.get(watched_id).unwrap().status == TransactionStatus::Confirmed {
                break available_at.elapsed();
            }
            assert!(
                available_at.elapsed() < Duration::from_secs(40),
                "receipt was never noticed"
            );
            sleep(Duration::from_millis(100)).await;
        };
        assert!(
            noticed_after <= Duration::from_secs(30),
            "noticed after {noticed_after:?}"
        );

        let remaining = WINDOW.saturating_sub(Duration::from_secs(40) + noticed_after);
        sleep(remaining).await;
        task.abort();

        // Old behaviour: a full pass over N records takes N / 16 * (RTT + 100 ms) plus the 5 s poll interval.
        let old_pass = 5.0 + (RECORDS as f64 / 16.0) * (LATENCY.as_secs_f64() + 0.1);
        let old_calls = (WINDOW.as_secs_f64() / old_pass * RECORDS as f64).ceil() as usize;
        let new_calls = calls.load(Ordering::Relaxed);
        assert!(
            new_calls <= old_calls,
            "{new_calls} calls in window exceeds old estimate {old_calls}"
        );
    }

    #[test]
    fn config_validation_accepts_defaults() {
        assert!(TransactionMonitorConfig::default().validate().is_ok());
    }

    #[test]
    fn config_validation_rejects_zero_values() {
        let configs = [
            TransactionMonitorConfig {
                unmined_timeout: Duration::ZERO,
                ..Default::default()
            },
            TransactionMonitorConfig {
                request_timeout: Duration::ZERO,
                ..Default::default()
            },
            TransactionMonitorConfig {
                safe_inspection_timeout: Duration::ZERO,
                ..Default::default()
            },
            TransactionMonitorConfig {
                revert_reason_timeout: Duration::ZERO,
                ..Default::default()
            },
            TransactionMonitorConfig {
                max_concurrent_checks: 0,
                ..Default::default()
            },
        ];
        let errors: Vec<String> = configs.iter().map(|c| c.validate().unwrap_err()).collect();
        insta::assert_yaml_snapshot!(errors);
    }

    fn create_monitor(
        store: Arc<TransactionStore>,
        provider: MockReceiptProvider,
    ) -> TransactionMonitor<MockReceiptProvider, NoSafeEnrichment> {
        TransactionMonitor::new(store, provider, TransactionMonitorConfig::default(), None)
    }

    fn create_monitor_with_safe_checker(
        store: Arc<TransactionStore>,
        provider: MockReceiptProvider,
        safe_checker: MockSafeAddressChecker,
    ) -> TransactionMonitor<MockReceiptProvider, MockSafeAddressChecker> {
        TransactionMonitor::new(
            store,
            provider,
            TransactionMonitorConfig::default(),
            Some(Arc::new(safe_checker)),
        )
    }

    #[test]
    fn test_unbounded_if_zero_caps_at_max_permits() {
        assert_eq!(unbounded_if_zero(0), Semaphore::MAX_PERMITS);
        assert_eq!(unbounded_if_zero(3), 3);
        assert_eq!(unbounded_if_zero(usize::MAX), Semaphore::MAX_PERMITS);
    }

    #[tokio::test]
    async fn test_monitor_accepts_oversized_trace_limits() {
        let config = TransactionMonitorConfig {
            enable_revert_reason_tracing: true,
            max_concurrent_trace_jobs: usize::MAX,
            max_queued_trace_jobs: usize::MAX,
            ..TransactionMonitorConfig::default()
        };
        let _monitor: TransactionMonitor<MockReceiptProvider, NoSafeEnrichment> = TransactionMonitor::new(
            Arc::new(TransactionStore::new()),
            MockReceiptProvider::new(),
            config,
            None,
        );
    }

    #[tokio::test]
    async fn test_monitor_updates_confirmed_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let tx_hash = test_tx_hash();
        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: vec![0x01],
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let id = record.id;
        store.insert(record).unwrap();

        // Set transaction as confirmed
        provider.set_status(tx_hash, Some(true));

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        // Verify status was updated
        let updated = store.get(id).unwrap();
        insta::assert_yaml_snapshot!(updated, {
            ".submitted_at" => "[timestamp]",
            ".confirmed_at" => "[timestamp]",
        });
    }

    #[tokio::test]
    async fn test_monitor_updates_reverted_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let tx_hash = test_tx_hash();
        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: vec![0x01],
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let id = record.id;
        store.insert(record).unwrap();

        // Set transaction as reverted
        provider.set_status(tx_hash, Some(false));

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        // Verify status was updated
        let updated = store.get(id).unwrap();
        insta::assert_yaml_snapshot!(updated, {
            ".submitted_at" => "[timestamp]",
        });
    }

    #[tokio::test]
    async fn test_monitor_handles_pending_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let tx_hash = test_tx_hash();
        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: vec![0x01],
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let id = record.id;
        store.insert(record).unwrap();

        // Transaction still pending (no status set)
        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        // Verify status unchanged
        let updated = store.get(id).unwrap();
        insta::assert_yaml_snapshot!(updated, {
            ".submitted_at" => "[timestamp]",
        });
    }

    #[tokio::test]
    async fn test_monitor_handles_timeout() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let tx_hash = test_tx_hash();
        // Create record with old timestamp (will be timed out)
        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: vec![0x01],
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now() - chrono::Duration::try_seconds(400).unwrap(), // 400 seconds ago
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let id = record.id;
        store.insert(record).unwrap();

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        // Verify timed out
        let updated = store.get(id).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert!(updated.error_message.is_some());
    }

    #[test]
    fn test_default_unmined_timeout_is_nine_gnosis_blocks() {
        assert_eq!(
            TransactionMonitorConfig::default().unmined_timeout,
            Duration::from_secs(45)
        );
    }

    #[tokio::test]
    async fn test_monitor_uses_configured_unmined_timeout() {
        let store = Arc::new(TransactionStore::new());
        let tx_hash = test_tx_hash();
        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: vec![0x01],
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now() - chrono::Duration::try_seconds(10).unwrap(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };
        let id = record.id;
        store.insert(record).unwrap();

        // Ten seconds old is well inside the 45s default, so the transaction stays submitted.
        let monitor = create_monitor(store.clone(), MockReceiptProvider::new());
        monitor.poll_once().await.unwrap();
        assert_eq!(store.get(id).unwrap().status, TransactionStatus::Submitted);

        // A shorter configured timeout marks the same transaction as timed out.
        let config = TransactionMonitorConfig {
            unmined_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let monitor: TransactionMonitor<MockReceiptProvider, NoSafeEnrichment> =
            TransactionMonitor::new(store.clone(), MockReceiptProvider::new(), config, None);
        monitor.poll_once().await.unwrap();
        assert_eq!(store.get(id).unwrap().status, TransactionStatus::Timeout);
    }

    #[test]
    fn test_classify_unmined() {
        assert_eq!(classify_unmined(false, 4, 5, 5), UnminedDiagnosis::Replaced);
        assert_eq!(classify_unmined(false, 5, 5, 5), UnminedDiagnosis::Dropped);
        assert_eq!(classify_unmined(false, 7, 5, 5), UnminedDiagnosis::Dropped);
        // Nonce 5 is the next one to mine: nothing waits ahead of it.
        assert_eq!(classify_unmined(true, 5, 5, 6), UnminedDiagnosis::Pending);
        // Nonce 6 waits behind the pending nonce 5.
        assert_eq!(classify_unmined(true, 6, 5, 7), UnminedDiagnosis::Queued);
        // Nonces 5, 6 and 7 are all pending: 7 is queued, not gapped.
        assert_eq!(classify_unmined(true, 7, 5, 8), UnminedDiagnosis::Queued);
        // Node not reporting mempool nonces: pending equals mined.
        assert_eq!(classify_unmined(true, 5, 5, 5), UnminedDiagnosis::Pending);
        assert_eq!(
            classify_unmined(true, 7, 5, 5),
            UnminedDiagnosis::NonceGap {
                nonce: 7,
                missing_nonce: 5
            }
        );
        // Nonce 5 is pending but 6 is missing.
        assert_eq!(
            classify_unmined(true, 7, 5, 6),
            UnminedDiagnosis::NonceGap {
                nonce: 7,
                missing_nonce: 6
            }
        );
        assert_eq!(classify_unmined(true, 4, 5, 5), UnminedDiagnosis::MinedSinceCheck);
    }

    /// Insert a submitted record for `raw_tx` that is already past the monitor timeout.
    fn insert_expired_record(store: &TransactionStore, raw_tx: Vec<u8>) -> Hash {
        let tx_hash = test_tx_hash();
        store
            .insert(TransactionRecord {
                id: TEST_UUID,
                raw_transaction: raw_tx,
                transaction_hash: tx_hash,
                status: TransactionStatus::Submitted,
                submitted_at: chrono::Utc::now() - chrono::Duration::try_seconds(400).unwrap(),
                confirmed_at: None,
                error_message: None,
                safe_execution: None,
                diagnosis: None,
                resume_generation: 0,
                last_resumed_at: None,
            })
            .unwrap();
        tx_hash
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_replaced_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let raw_tx = create_raw_tx_to(&[0x11; 20]).await;
        let (signer, nonce) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_mined_nonce(signer, nonce + 1);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(updated.error_message, Some(UnminedDiagnosis::Replaced.message()));
        assert_eq!(updated.diagnosis.unwrap().reason, UnminedReason::Replaced);
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_dropped_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        insert_expired_record(&store, create_raw_tx_to(&[0x11; 20]).await);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(updated.error_message, Some(UnminedDiagnosis::Dropped.message()));
        assert_eq!(updated.diagnosis.unwrap().reason, UnminedReason::Dropped);
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_queued_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Signed with a 1 gwei gas price, which covers the recommendation, behind pending nonce 0.
        let raw_tx = create_raw_tx_with_nonce(&[0x11; 20], 1).await;
        let (signer, _) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(900_000_000, 100_000_000);
        provider.set_mined_nonce(signer, 0);
        provider.set_pending_nonce(signer, 2);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(updated.error_message, Some(UnminedDiagnosis::Queued.message()));
        insta::assert_yaml_snapshot!(updated.diagnosis);
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_underpriced_transaction() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // The recommendation is above the 1 gwei the transaction was signed with.
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(2_000_000_000, 100_000_000);
        insert_expired_record(&store, create_raw_tx_to(&[0x11; 20]).await);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(updated.error_message, Some(UnminedDiagnosis::Underpriced.message()));
        insta::assert_yaml_snapshot!(updated.diagnosis);
    }

    #[tokio::test]
    async fn test_monitor_timeout_underpriced_replacement_is_bumped_by_an_eighth() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // The recommendation is only just above the signed fee, so the 12.5% bump dominates.
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(1_050_000_000, 50_000_000);
        insert_expired_record(
            &store,
            create_raw_eip1559_tx(&[0x11; 20], 1_000_000_000, 10_000_000).await,
        );

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let diagnosis = store.get(TEST_UUID).unwrap().diagnosis.unwrap();
        assert_eq!(diagnosis.reason, UnminedReason::Underpriced);
        insta::assert_yaml_snapshot!(diagnosis);
    }

    #[tokio::test]
    async fn test_monitor_timeout_keeps_queued_when_fee_estimate_fails() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let raw_tx = create_raw_tx_with_nonce(&[0x11; 20], 1).await;
        let (signer, _) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_mined_nonce(signer, 0);
        provider.set_pending_nonce(signer, 2);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        let diagnosis = updated.diagnosis.unwrap();
        assert_eq!(diagnosis.reason, UnminedReason::Queued);
        assert!(diagnosis.signed_fees.is_some());
        assert_eq!(diagnosis.recommended_fees, None);
        assert_eq!(diagnosis.min_replacement_fees, None);
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_underpriced_when_only_the_priority_fee_is_low() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // The max fee covers the recommendation, the priority fee does not.
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(900_000_000, 50_000_000);
        insert_expired_record(
            &store,
            create_raw_eip1559_tx(&[0x11; 20], 1_000_000_000, 10_000_000).await,
        );

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let diagnosis = store.get(TEST_UUID).unwrap().diagnosis.unwrap();
        assert_eq!(diagnosis.reason, UnminedReason::Underpriced);
    }

    #[tokio::test]
    async fn test_monitor_timeout_dropped_transaction_carries_recommended_fees() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        provider.set_recommended_fees(2_000_000_000, 100_000_000);
        insert_expired_record(&store, create_raw_tx_to(&[0x11; 20]).await);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        insta::assert_yaml_snapshot!(store.get(TEST_UUID).unwrap().diagnosis);
    }

    #[tokio::test]
    async fn test_monitor_timeout_is_skipped_when_resubmitted_during_the_check() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(900_000_000, 100_000_000);
        provider.resume_during_diagnosis.insert((), (store.clone(), TEST_UUID));
        insert_expired_record(&store, create_raw_tx_to(&[0x11; 20]).await);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Submitted);
        assert_eq!(updated.diagnosis, None);
        assert_eq!(store.list_submitted_fair().len(), 1);
    }

    #[test]
    fn test_min_replacement_fees_round_up_and_respect_recommendation() {
        let fees = |max_fee_per_gas, max_priority_fee_per_gas| FeePair {
            max_fee_per_gas,
            max_priority_fee_per_gas,
        };
        assert_eq!(min_replacement_fees(fees(1_000, 8), fees(0, 0)), fees(1_125, 9));
        assert_eq!(min_replacement_fees(fees(1_000, 8), fees(2_000, 100)), fees(2_000, 100));
        assert_eq!(min_replacement_fees(fees(1, 1), fees(0, 0)), fees(2, 2));
        assert_eq!(min_replacement_fees(fees(0, 0), fees(0, 0)), fees(0, 0));
    }

    #[test]
    fn test_min_replacement_fees_never_fall_below_the_signed_fee_at_the_u128_range() {
        let fees = |max_fee_per_gas, max_priority_fee_per_gas| FeePair {
            max_fee_per_gas,
            max_priority_fee_per_gas,
        };
        let large = 1u128 << 120;
        assert_eq!(
            min_replacement_fees(fees(large, large), fees(0, 0)),
            fees(large + (large >> 3), large + (large >> 3))
        );
        // The raised fee still fits just below the top of the range.
        let fits = u128::MAX - (u128::MAX >> 3) - 1;
        let expected = fits + fits.div_ceil(8);
        assert_eq!(
            min_replacement_fees(fees(fits, fits), fees(0, 0)),
            fees(expected, expected)
        );
        // One above it no longer fits and saturates.
        let over = fits + 1;
        assert_eq!(
            min_replacement_fees(fees(over, over), fees(0, 0)),
            fees(
                over.saturating_add(over.div_ceil(8)),
                over.saturating_add(over.div_ceil(8))
            )
        );
        assert_eq!(min_replacement_fees(fees(u128::MAX, 1), fees(0, 0)), fees(u128::MAX, 2));
        assert_eq!(
            min_replacement_fees(fees(u128::MAX - 1, u128::MAX), fees(0, 0)),
            fees(u128::MAX, u128::MAX)
        );
    }

    #[tokio::test]
    async fn test_monitor_timeout_first_in_line_with_adequate_fees_is_not_reported_as_queued() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Nonces 0 to 4 are mined and nonce 5 is pending: nothing waits ahead of it.
        let raw_tx = create_raw_tx_with_nonce(&[0x11; 20], 5).await;
        let (signer, _) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(900_000_000, 100_000_000);
        provider.set_mined_nonce(signer, 5);
        provider.set_pending_nonce(signer, 6);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(updated.error_message, Some(UnminedDiagnosis::Pending.message()));
        assert_eq!(updated.diagnosis.unwrap().reason, UnminedReason::Unknown);
    }

    #[tokio::test]
    async fn test_monitor_timeout_first_in_line_below_the_recommended_fee_is_underpriced() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let raw_tx = create_raw_tx_with_nonce(&[0x11; 20], 5).await;
        let (signer, _) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(2_000_000_000, 100_000_000);
        provider.set_mined_nonce(signer, 5);
        provider.set_pending_nonce(signer, 6);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        assert_eq!(
            store.get(TEST_UUID).unwrap().diagnosis.unwrap().reason,
            UnminedReason::Underpriced
        );
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_transaction_behind_pending_nonces_as_queued() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Nonces 5, 6 and 7 are all pending; 7 is queued behind the others.
        let raw_tx = create_raw_tx_with_nonce(&[0x11; 20], 7).await;
        let (signer, _) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_recommended_fees(900_000_000, 100_000_000);
        provider.set_mined_nonce(signer, 5);
        provider.set_pending_nonce(signer, 8);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(updated.error_message, Some(UnminedDiagnosis::Queued.message()));
        assert_eq!(updated.diagnosis.unwrap().reason, UnminedReason::Queued);
    }

    #[tokio::test]
    async fn test_monitor_timeout_reports_nonce_gap() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Nonce 5 is pending but 6 is missing, so 7 cannot be mined.
        let raw_tx = create_raw_tx_with_nonce(&[0x11; 20], 7).await;
        let (signer, _) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_mined_nonce(signer, 5);
        provider.set_pending_nonce(signer, 6);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        let updated = store.get(TEST_UUID).unwrap();
        assert_eq!(updated.status, TransactionStatus::Timeout);
        assert_eq!(
            updated.error_message,
            Some(
                UnminedDiagnosis::NonceGap {
                    nonce: 7,
                    missing_nonce: 6
                }
                .message()
            )
        );
        assert_eq!(updated.diagnosis.unwrap().reason, UnminedReason::NonceGap);
    }

    #[tokio::test]
    async fn test_monitor_timeout_skips_transaction_mined_since_check() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let raw_tx = create_raw_tx_to(&[0x11; 20]).await;
        let (signer, nonce) = decode_transaction_signer_and_nonce(&raw_tx).unwrap();
        provider.set_known(test_tx_hash());
        provider.set_mined_nonce(signer, nonce + 1);
        insert_expired_record(&store, raw_tx);

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        assert_eq!(store.get(TEST_UUID).unwrap().status, TransactionStatus::Submitted);
    }

    #[tokio::test]
    async fn test_monitor_handles_multiple_transactions() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Create multiple transactions with different statuses
        let tx_hash1 = Hash::from([1u8; 32]);
        let tx_hash2 = Hash::from([2u8; 32]);

        let record1 = TransactionRecord {
            id: Uuid::from_u128(1),
            raw_transaction: vec![0x01],
            transaction_hash: tx_hash1,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let record2 = TransactionRecord {
            id: Uuid::from_u128(2),
            raw_transaction: vec![0x02],
            transaction_hash: tx_hash2,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let id1 = record1.id;
        let id2 = record2.id;

        store.insert(record1).unwrap();
        store.insert(record2).unwrap();

        // Set different statuses
        provider.set_status(tx_hash1, Some(true)); // Confirmed
        provider.set_status(tx_hash2, Some(false)); // Reverted

        let monitor = create_monitor(store.clone(), provider);
        monitor.poll_once().await.unwrap();

        // Verify both were updated correctly
        let updated1 = store.get(id1).unwrap();
        assert_eq!(updated1.status, TransactionStatus::Confirmed);

        let updated2 = store.get(id2).unwrap();
        assert_eq!(updated2.status, TransactionStatus::Reverted);
    }

    #[tokio::test]
    async fn test_hanging_receipt_check_does_not_block_other_transactions() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();
        let hanging_hash = Hash::from([1u8; 32]);
        let confirmed_hash = Hash::from([2u8; 32]);
        let hanging_id = Uuid::from_u128(1);
        let confirmed_id = Uuid::from_u128(2);

        for (id, transaction_hash) in [(hanging_id, hanging_hash), (confirmed_id, confirmed_hash)] {
            store
                .insert(TransactionRecord {
                    id,
                    raw_transaction: vec![0x01],
                    transaction_hash,
                    status: TransactionStatus::Submitted,
                    submitted_at: Utc::now(),
                    confirmed_at: None,
                    error_message: None,
                    safe_execution: None,
                    diagnosis: None,
                    resume_generation: 0,
                    last_resumed_at: None,
                })
                .unwrap();
        }

        provider.set_status_hanging(hanging_hash);
        provider.set_status(confirmed_hash, Some(true));

        let config = TransactionMonitorConfig {
            request_timeout: Duration::from_millis(50),
            max_concurrent_checks: 2,
            ..Default::default()
        };
        let monitor = TransactionMonitor::new(store.clone(), provider, config, None::<Arc<NoSafeEnrichment>>);

        tokio::time::timeout(Duration::from_millis(200), monitor.poll_once())
            .await
            .expect("Monitor poll should be bounded")
            .unwrap();

        assert_eq!(store.get(hanging_id).unwrap().status, TransactionStatus::Submitted);
        assert_eq!(store.get(confirmed_id).unwrap().status, TransactionStatus::Confirmed);
    }

    #[tokio::test]
    async fn test_hanging_safe_inspection_leaves_transaction_non_terminal() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();
        let tx_hash = test_tx_hash();
        provider.set_status(tx_hash, Some(true));

        store
            .insert(TransactionRecord {
                id: TEST_UUID,
                raw_transaction: create_raw_tx_to(&[0xAA; 20]).await,
                transaction_hash: tx_hash,
                status: TransactionStatus::Submitted,
                submitted_at: Utc::now(),
                confirmed_at: None,
                error_message: None,
                safe_execution: None,
                diagnosis: None,
                resume_generation: 0,
                last_resumed_at: None,
            })
            .unwrap();

        let config = TransactionMonitorConfig {
            safe_inspection_timeout: Duration::from_millis(50),
            ..Default::default()
        };
        let monitor = TransactionMonitor::new(
            store.clone(),
            provider,
            config,
            Some(Arc::new(HangingSafeAddressChecker)),
        );

        tokio::time::timeout(Duration::from_millis(200), monitor.poll_once())
            .await
            .expect("Safe inspection should be bounded")
            .unwrap();

        assert_eq!(store.get(TEST_UUID).unwrap().status, TransactionStatus::Submitted);
    }

    #[tokio::test]
    async fn test_known_safe_uses_one_receipt_for_status_and_execution_logs() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();
        let safe_address = [0xAA; 20];
        let tx_hash = test_tx_hash();
        provider.set_status(tx_hash, Some(true));
        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionSuccess::SIGNATURE_HASH.0],
                data: vec![0u8; 64],
            }],
        );
        store
            .insert(TransactionRecord {
                id: TEST_UUID,
                raw_transaction: create_raw_tx_to(&safe_address).await,
                transaction_hash: tx_hash,
                status: TransactionStatus::Submitted,
                submitted_at: Utc::now(),
                confirmed_at: None,
                error_message: None,
                safe_execution: None,
                diagnosis: None,
                resume_generation: 0,
                last_resumed_at: None,
            })
            .unwrap();

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);
        let monitor = create_monitor_with_safe_checker(store.clone(), provider, safe_checker);
        monitor.poll_once().await.unwrap();

        let record = store.get(TEST_UUID).unwrap();
        assert_eq!(record.status, TransactionStatus::Confirmed);
        assert_eq!(monitor.receipt_provider.receipt_call_count(), 1);
    }

    #[tokio::test]
    async fn test_hanging_revert_reason_trace_does_not_delay_safe_failure() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();
        let safe_address = [0xAA; 20];
        let tx_hash = test_tx_hash();
        provider.set_status(tx_hash, Some(true));
        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionFailure::SIGNATURE_HASH.0],
                data: vec![0u8; 64],
            }],
        );
        provider.set_revert_reason_hanging(tx_hash);

        store
            .insert(TransactionRecord {
                id: TEST_UUID,
                raw_transaction: create_raw_tx_to(&safe_address).await,
                transaction_hash: tx_hash,
                status: TransactionStatus::Submitted,
                submitted_at: Utc::now(),
                confirmed_at: None,
                error_message: None,
                safe_execution: None,
                diagnosis: None,
                resume_generation: 0,
                last_resumed_at: None,
            })
            .unwrap();

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);
        let config = TransactionMonitorConfig {
            revert_reason_timeout: Duration::from_millis(50),
            ..Default::default()
        };
        let monitor = TransactionMonitor::new(store.clone(), provider, config, Some(Arc::new(safe_checker)));

        tokio::time::timeout(Duration::from_millis(200), monitor.poll_once())
            .await
            .expect("Revert-reason tracing should be bounded")
            .unwrap();

        let record = store.get(TEST_UUID).unwrap();
        assert_eq!(record.status, TransactionStatus::Confirmed);
        let safe_execution = record.safe_execution.expect("Safe failure outcome should be retained");
        assert!(!safe_execution.success);
        assert_eq!(safe_execution.revert_reason, None);
    }

    // =========================================================================
    // try_enrich_safe_execution tests
    // =========================================================================

    #[tokio::test]
    async fn test_enrich_safe_execution_succeeds_for_known_safe() {
        let safe_address = [0xAA; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x11u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set up receipt logs with ExecutionSuccess event
        let safe_tx_hash_bytes = [0x42u8; 32];
        let mut log_data = vec![0u8; 64];
        log_data[..32].copy_from_slice(&safe_tx_hash_bytes);

        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionSuccess::SIGNATURE_HASH.0],
                data: log_data,
            }],
        );

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        insta::assert_yaml_snapshot!(&result);
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_receipt_fetch_fails() {
        let safe_address = [0xBB; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x22u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set receipt logs to return an error
        provider.set_receipt_logs_error(tx_hash, "RPC timeout".to_string());

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        assert!(result.is_none(), "should return None when receipt fetch fails");
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_unknown_address() {
        let target_address = [0xCC; 20];
        let raw_tx = create_raw_tx_to(&target_address).await;
        let tx_hash = Hash::from([0x33u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Safe checker does NOT recognize this address
        let safe_checker = MockSafeAddressChecker::new();

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        assert!(result.is_none(), "should return None for unknown addresses");
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_no_safe_checker() {
        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: vec![0x01],
            transaction_hash: test_tx_hash(),
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        // Monitor without safe_checker (None)
        let monitor = create_monitor(store, provider);
        let result = monitor.try_enrich_safe_execution(&record).await;

        assert!(result.is_none(), "should return None when safe_checker is None");
    }

    #[tokio::test]
    async fn test_poll_once_confirms_with_safe_execution_atomically() {
        let safe_address = [0xDD; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x44u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Transaction is confirmed
        provider.set_status(tx_hash, Some(true));

        // Set up receipt logs with ExecutionSuccess event
        let mut log_data = vec![0u8; 64];
        log_data[0] = 0xEE;

        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionSuccess::SIGNATURE_HASH.0],
                data: log_data,
            }],
        );

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: chrono::Utc::now(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        let id = record.id;
        store.insert(record).unwrap();

        let monitor = create_monitor_with_safe_checker(store.clone(), provider, safe_checker);
        monitor.poll_once().await.unwrap();

        // Both status and safe_execution should be set atomically
        let updated = store.get(id).unwrap();
        insta::assert_yaml_snapshot!(updated, {
            ".submitted_at" => "[timestamp]",
            ".confirmed_at" => "[timestamp]",
            ".raw_transaction" => "[raw_tx]",
        });
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_via_module_address() {
        let module_address = [0xEE; 20];
        let safe_address = [0xFF; 20];
        let raw_tx = create_raw_tx_to(&module_address).await;
        let tx_hash = Hash::from([0x55u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set up receipt logs with ExecutionFromModuleSuccess event emitted by the Safe
        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionFromModuleSuccess::SIGNATURE_HASH.0, {
                    // module address padded to 32 bytes (indexed address parameter)
                    let mut topic = [0u8; 32];
                    topic[12..].copy_from_slice(&module_address);
                    topic
                }],
                data: vec![],
            }],
        );

        let safe_checker = MockSafeAddressChecker::new();
        // Register the module -> safe mapping (not the safe directly)
        safe_checker.add_module(module_address, safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        insta::assert_yaml_snapshot!(&result);
    }

    // =========================================================================
    // Revert reason extraction tests
    // =========================================================================

    #[tokio::test]
    async fn test_enrich_safe_execution_failure_with_revert_reason() {
        let safe_address = [0xAA; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x66u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set up receipt logs with ExecutionFailure event
        let safe_tx_hash_bytes = [0x42u8; 32];
        let mut log_data = vec![0u8; 64];
        log_data[..32].copy_from_slice(&safe_tx_hash_bytes);

        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionFailure::SIGNATURE_HASH.0],
                data: log_data,
            }],
        );

        // Set up a revert reason for this transaction
        provider.set_revert_reason(tx_hash, Ok(Some("insufficient funds".to_string())));

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        insta::assert_yaml_snapshot!(&result);
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_failure_revert_reason_rpc_error() {
        let safe_address = [0xAA; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x77u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set up receipt logs with ExecutionFailure event
        let mut log_data = vec![0u8; 64];
        log_data[0] = 0x42;

        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionFailure::SIGNATURE_HASH.0],
                data: log_data,
            }],
        );

        // Simulate RPC error when fetching revert reason
        provider.set_revert_reason(tx_hash, Err("RPC timeout".to_string()));

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        insta::assert_yaml_snapshot!(&result);
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_failure_revert_reason_none() {
        let safe_address = [0xAA; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x88u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set up receipt logs with ExecutionFailure event
        let mut log_data = vec![0u8; 64];
        log_data[0] = 0x42;

        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionFailure::SIGNATURE_HASH.0],
                data: log_data,
            }],
        );

        // get_revert_reason returns Ok(None) — tracing succeeded but no decodable reason
        provider.set_revert_reason(tx_hash, Ok(None));

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        insta::assert_yaml_snapshot!(&result);
    }

    #[tokio::test]
    async fn test_enrich_safe_execution_success_does_not_call_revert_reason() {
        let safe_address = [0xAA; 20];
        let raw_tx = create_raw_tx_to(&safe_address).await;
        let tx_hash = Hash::from([0x99u8; 32]);

        let store = Arc::new(TransactionStore::new());
        let provider = MockReceiptProvider::new();

        // Set up receipt logs with ExecutionSuccess event
        let safe_tx_hash_bytes = [0x42u8; 32];
        let mut log_data = vec![0u8; 64];
        log_data[..32].copy_from_slice(&safe_tx_hash_bytes);

        provider.set_receipt_logs(
            tx_hash,
            vec![ReceiptLog {
                address: safe_address,
                topics: vec![ExecutionSuccess::SIGNATURE_HASH.0],
                data: log_data,
            }],
        );

        // Set a revert reason that should NOT be used (success path skips it)
        provider.set_revert_reason(tx_hash, Ok(Some("should not appear".to_string())));

        let safe_checker = MockSafeAddressChecker::new();
        safe_checker.add_safe(safe_address);

        let record = TransactionRecord {
            id: TEST_UUID,
            raw_transaction: raw_tx,
            transaction_hash: tx_hash,
            status: TransactionStatus::Submitted,
            submitted_at: test_timestamp(),
            confirmed_at: None,
            error_message: None,
            safe_execution: None,
            diagnosis: None,
            resume_generation: 0,
            last_resumed_at: None,
        };

        store.insert(record.clone()).unwrap();

        let monitor = create_monitor_with_safe_checker(store, provider, safe_checker);
        let result = monitor.try_enrich_safe_execution(&record).await;

        let exec = result.expect("enrichment should return a result");
        assert!(exec.success);
        assert!(
            exec.revert_reason.is_none(),
            "revert_reason should be None for successful executions"
        );
    }
}
