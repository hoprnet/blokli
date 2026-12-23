//! Indexer state management for coordinating block processing and subscriptions
//!
//! This module provides the IndexerState type which coordinates between:
//! - Block processing in the indexer (requires write lock)
//! - Subscription initialization (requires read lock)
//!
//! The synchronization ensures no race conditions when capturing the watermark
//! for subscriptions, guaranteeing no duplicates or data loss.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_broadcast::{InactiveReceiver, Receiver, Sender, TrySendError, broadcast};
use blokli_api_types::{
    Account, ChannelUpdate, CurvyCommittedNote, CurvyCommittedNullifier, CurvyPendingNote, RedeemTicketDetails,
    RedemptionResult, ServiceTypeUpdate, ServiceUpdate, TicketParameters, TokenValueString, UInt64,
};
use hopr_types::primitive::prelude::{Address, HoprBalance};
#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::telemetry::SimpleGauge;
use thiserror::Error;
use tokio::sync::RwLock;
#[cfg(all(feature = "telemetry", not(test)))]
use tracing::error;

use crate::verification::VerificationStatus;

/// Longest a synchronized read waits for the watermark lock.
///
/// Block processing normally holds the lock for a few seconds at most, but a transient RPC retry
/// in a block that keeps the lock - a reorg-corrected block, or the per-log fallback - can hold it
/// for the whole outage. A read that cannot take the lock within this deadline gives up instead of
/// hanging until the indexer resumes; the deadline is well above what normal processing needs.
#[cfg(not(test))]
const WATERMARK_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Test builds use a short wait so the lock-timeout test finishes quickly.
#[cfg(test)]
const WATERMARK_LOCK_TIMEOUT: Duration = Duration::from_secs(1);

/// Why a synchronized read gave up.
///
/// The two cases carry their own deadline so callers can report which one elapsed: a busy indexer
/// is not the same as a slow read.
#[derive(Debug, Error)]
pub enum SynchronizedReadError {
    /// The watermark lock could not be taken within its deadline, so the read never ran.
    #[error("the watermark lock was not available within {0:?}")]
    LockTimeout(Duration),

    /// The read held the watermark lock but did not complete within its deadline.
    #[error("the read did not complete within {0:?}")]
    ReadTimeout(Duration),
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_EVENT_BUS_FILL_RATIO: Option<SimpleGauge> =
        SimpleGauge::new(
            "blokli_event_bus_fill_ratio",
            "Fill of the subscription event bus (0 to 1): events not yet read by the slowest subscriber over the bus capacity, sampled only when an event is published, so it can read stale-high while idle after a burst",
    ).inspect_err(|error| error!(%error, metric = "blokli_event_bus_fill_ratio", "failed to register telemetry metric")).ok();
}

/// Internal event payload for a ticket redemption observed on-chain.
///
/// Carries all fields needed to identify the ticket and report the outcome.
/// The `channel_id` field is used for subscription filtering and stripped
/// before the event is yielded to GraphQL clients (see `From` impl below).
///
/// # Examples
///
/// ```
/// use blokli_api_types::{RedeemTicketDetails, RedemptionResult};
/// use blokli_chain_indexer::state::RedeemTicketDetailsInfo;
///
/// let info = RedeemTicketDetailsInfo {
///     issuer_address: "0xaabbccdd".to_string(),
///     recipient_address: "0xddeeff00".to_string(),
///     epoch: 1,
///     index: 0,
///     channel_id: "14a2c4f5".to_string(),
///     result: RedemptionResult::Redeemed,
/// };
/// let gql: RedeemTicketDetails = info.into();
/// ```
#[derive(Debug, Clone)]
pub struct RedeemTicketDetailsInfo {
    /// Issuer account on-chain address in hexadecimal format
    pub issuer_address: String,
    /// Recipient account on-chain address in hexadecimal format
    pub recipient_address: String,
    /// Epoch of the channel where the ticket was redeemed
    pub epoch: u32,
    /// Channel ID in lowercase hex (no `0x` prefix), used for subscription filtering
    pub channel_id: String,
    /// Index of the ticket within the channel epoch
    pub index: u64,
    /// Outcome of the redemption attempt
    pub result: RedemptionResult,
}

impl From<RedeemTicketDetailsInfo> for RedeemTicketDetails {
    fn from(value: RedeemTicketDetailsInfo) -> Self {
        Self {
            issuer_address: value.issuer_address,
            recipient_address: value.recipient_address,
            epoch: UInt64(value.epoch as u64),
            index: UInt64(value.index),
            result: value.result,
        }
    }
}

/// An [`IndexerEvent`] together with the moment it was published to the event bus
///
/// Subscribers use `published_at` to measure how long an event took to reach them.
#[derive(Clone, Debug)]
pub struct PublishedEvent {
    /// When the event was published to the bus
    pub published_at: Instant,
    /// The event itself
    pub event: IndexerEvent,
}

impl PublishedEvent {
    /// Stamps `event` with the current time
    pub fn new(event: IndexerEvent) -> Self {
        Self {
            published_at: Instant::now(),
            event,
        }
    }

    /// The event carried by this bus entry
    pub fn event(&self) -> &IndexerEvent {
        &self.event
    }
}

/// Event type for the subscription event bus
///
/// Represents changes to accounts, channels, and protocol parameters that should be broadcast to subscribers.
/// Events contain complete GraphQL data to avoid additional database queries per subscriber
/// and to ensure temporal consistency.
///
/// The bus carries each event as an [`Arc`], so delivering it to a subscriber is a reference count
/// increment; a subscriber clones only the payload it actually yields.
#[derive(Clone, Debug)]
pub enum IndexerEvent {
    /// An account was updated (balance change, announcement, safe registration, etc.)
    ///
    /// Contains complete account data including all balances and multiaddresses.
    AccountUpdated(Account),

    /// A channel was updated (opened, closed, balance changed, etc.)
    ///
    /// Contains complete channel data plus both participating accounts.
    ChannelUpdated(Box<ChannelUpdate>),

    /// Key binding fee was updated
    KeyBindingFeeUpdated(TokenValueString),

    /// A new safe was deployed
    SafeDeployed(Address),

    /// A tracked Safe approved a new wxHOPR allowance (absolute value) for the Channels contract.
    SafeHoprAllowanceUpdated { safe: Address, allowance: HoprBalance },

    /// Ticket parameters (price or winning probability) were updated
    ///
    /// Contains both ticket price and winning probability since both are needed
    /// for the GraphQL subscription.
    TicketParametersUpdated(TicketParameters),

    /// A ticket redemption was observed on-chain (either accepted or rejected).
    ///
    /// Carries all fields needed to identify the ticket and report the outcome.
    /// Subscribers filter by channel ID, issuer, or recipient address.
    TicketRedeemed(RedeemTicketDetailsInfo),

    /// A note emitted by the Curvy Aggregator's `PendingNotes` event.
    CurvyPendingNote(CurvyPendingNote),

    /// A note emitted by the Curvy Aggregator's `CommittedNotes` event.
    CurvyCommittedNote(CurvyCommittedNote),

    /// A nullifier emitted by the Curvy Aggregator's `CommittedNullifiers` event.
    CurvyCommittedNullifier(CurvyCommittedNullifier),

    /// A service registry entry was registered, updated or deregistered.
    ///
    /// Carries the kind of change explicitly, because a deregistration leaves no entry behind
    /// and a registration is not distinguishable from an update by its timestamps alone.
    ServiceEntryUpdated(ServiceUpdate),

    /// Service-type or registry-wide configuration changed.
    ServiceTypeUpdated(ServiceTypeUpdate),
}

/// Shared state for coordinating indexer operations with subscriptions
///
/// The IndexerState uses a RwLock to coordinate between:
/// - Block processing (acquires write lock while processing)
/// - Subscription initialization (acquires read lock to capture watermark)
///
/// This ensures that when a subscription captures its watermark, no block
/// processing is in progress, preventing race conditions.
#[derive(Clone)]
pub struct IndexerState {
    /// RwLock for coordinating block processing and watermark capture
    ///
    /// - Write lock: Held during block processing
    /// - Read lock: Held during subscription watermark capture
    coordination_lock: Arc<RwLock<()>>,

    /// Event bus sender for broadcasting account and channel updates
    ///
    /// Block processing publishes events here after completing each block.
    /// Subscriptions receive events via receivers cloned from this sender.
    event_bus: Sender<Arc<PublishedEvent>>,

    /// Shutdown signal sender for reorg handling
    ///
    /// When a reorg is detected, a signal is sent to all active subscriptions
    /// to terminate and allow clients to reconnect with fresh state.
    shutdown_signal: Sender<()>,

    /// Initial receiver kept alive to maintain channel state
    ///
    /// Kept inactive so the channel stays open without counting as a subscriber: an active receiver
    /// that is never read would keep the whole buffer of events alive, and would force every
    /// subscriber to clone each event instead of taking the last copy.
    _event_bus_rx: Arc<InactiveReceiver<Arc<PublishedEvent>>>,

    /// Initial shutdown receiver kept alive to maintain channel state
    _shutdown_rx: Arc<Receiver<()>>,

    /// Monotonic counter used to trigger Safe filter refreshes.
    safe_filter_epoch: Arc<AtomicU64>,

    /// Number of reorganizations signaled to subscriptions.
    reorg_epoch: Arc<AtomicU64>,

    /// Number of blocks whose writes completed but whose indexed-block update failed.
    failed_indexed_block_updates: Arc<AtomicU64>,

    /// Coordination between block processing and the Safe owner refresh task.
    safe_owner_sync: Arc<SafeOwnerSync>,

    /// Safes reported to the background module lookup task.
    safe_module_sync: Arc<SafeModuleSync>,

    /// Sticky flag that records a mismatch found by post-finality verification.
    ///
    /// The API readiness checker and the indexer share this flag. While the flag is set, readiness
    /// reports the service as not ready and the indexer stops advancing.
    verification_status: VerificationStatus,
}

/// Shared bookkeeping between block processing and the background Safe owner refresh.
///
/// Block processing reports Safes that need an owner snapshot (a read at discovery failed, a stored
/// snapshot was dropped) and the owner events it processed. The refresh task reads the reported
/// Safes over RPC, and the indexing loop uses the event record to drop snapshot reads that were
/// pinned before an event that has been processed since.
#[derive(Default)]
struct SafeOwnerSync {
    /// Safes reported since the refresh task last looked.
    pending: Mutex<HashSet<Address>>,
    /// Every Safe not yet synced: reported and not yet stored (queued, being read, being stored, in backoff).
    unsynced: Mutex<HashSet<Address>>,
    /// Highest block of an owner or threshold event processed per Safe. An entry is removed when a stored
    /// snapshot covers it, so the map is bounded by the number of Safes that currently await a snapshot.
    event_blocks: Mutex<HashMap<Address, u64>>,
    /// Safes discovered live whose `SafeDeployed` announcement waits for their first stored owner snapshot.
    awaiting_announcement: Mutex<HashSet<Address>>,
    wakeup: tokio::sync::Notify,
}

/// Safes without a module, reported by block processing to the background module lookup.
#[derive(Default)]
struct SafeModuleSync {
    /// Safes reported since the lookup task last looked.
    pending: Mutex<HashSet<Address>>,
    wakeup: tokio::sync::Notify,
}

impl std::fmt::Debug for IndexerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexerState")
            .field("coordination_lock", &"Arc<RwLock<()>>")
            .field("event_bus", &"Sender<Arc<PublishedEvent>>")
            .field("shutdown_signal", &"Sender<()>")
            .field("_event_bus_rx", &"Arc<InactiveReceiver<Arc<PublishedEvent>>>")
            .field("_shutdown_rx", &"Arc<Receiver<()>>")
            .field("safe_filter_epoch", &"Arc<AtomicU64>")
            .field("reorg_epoch", &"Arc<AtomicU64>")
            .field("failed_indexed_block_updates", &"Arc<AtomicU64>")
            .field("safe_owner_sync", &"Arc<SafeOwnerSync>")
            .field("safe_module_sync", &"Arc<SafeModuleSync>")
            .field("verification_status", &self.verification_status)
            .finish()
    }
}

impl IndexerState {
    /// Creates a new IndexerState with specified buffer sizes
    ///
    /// # Arguments
    ///
    /// * `event_bus_capacity` - Capacity of the event bus channel (default: 1000)
    /// * `shutdown_signal_capacity` - Capacity of the shutdown signal channel (default: 10)
    ///
    /// # Returns
    ///
    /// A new IndexerState instance ready for use
    pub fn new(event_bus_capacity: usize, shutdown_signal_capacity: usize) -> Self {
        // Create broadcast channels, keeping the initial receivers alive
        let (mut event_bus, event_bus_rx) = broadcast(event_bus_capacity);
        let (mut shutdown_signal, shutdown_rx) = broadcast(shutdown_signal_capacity);

        // Set overflow behavior to allow new receivers to miss old messages if they can't keep up
        event_bus.set_overflow(true);
        shutdown_signal.set_overflow(true);

        Self {
            coordination_lock: Arc::new(RwLock::new(())),
            event_bus,
            shutdown_signal,
            _event_bus_rx: Arc::new(event_bus_rx.deactivate()),
            _shutdown_rx: Arc::new(shutdown_rx),
            safe_filter_epoch: Arc::new(AtomicU64::new(0)),
            reorg_epoch: Arc::new(AtomicU64::new(0)),
            failed_indexed_block_updates: Arc::new(AtomicU64::new(0)),
            safe_owner_sync: Arc::new(SafeOwnerSync::default()),
            safe_module_sync: Arc::new(SafeModuleSync::default()),
            verification_status: VerificationStatus::default(),
        }
    }

    /// Acquires write lock for block processing
    ///
    /// This should be called at the start of processing each block and held
    /// until all database writes for that block are complete.
    ///
    /// # Returns
    ///
    /// A write lock guard that must be held until block processing completes
    pub async fn acquire_processing_lock(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.coordination_lock.write().await
    }

    /// Acquires read lock for subscription watermark capture
    ///
    /// This should be called when initializing a subscription to ensure
    /// the watermark is captured atomically with subscribing to the event bus.
    ///
    /// # Returns
    ///
    /// A read lock guard that should be held during watermark capture
    pub async fn acquire_watermark_lock(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.coordination_lock.read().await
    }

    /// Runs `read` while holding the watermark lock, giving up once it has taken `timeout`
    ///
    /// Block processing waits for every holder of the watermark lock, so a read that stalls
    /// while holding it - a database query waiting for a free connection, say - stalls the
    /// indexer with it. Bounding the read keeps that wait short: on timeout the read is dropped
    /// and the lock is released.
    ///
    /// Waiting for the lock is bounded too, with a much longer deadline: normal block processing
    /// can hold it for a few seconds, and a transient RPC retry in a block that keeps the lock can
    /// hold it for the whole outage. Without that bound the read would hang until the indexer
    /// resumes.
    ///
    /// # Errors
    ///
    /// Returns [`SynchronizedReadError::LockTimeout`] if the lock could not be taken within the
    /// lock deadline, so the read never ran, or [`SynchronizedReadError::ReadTimeout`] if `read`
    /// did not complete within `timeout`
    pub async fn read_synchronized<F>(&self, timeout: Duration, read: F) -> Result<F::Output, SynchronizedReadError>
    where
        F: Future,
    {
        let _lock = tokio::time::timeout(WATERMARK_LOCK_TIMEOUT, self.acquire_watermark_lock())
            .await
            .map_err(|_| SynchronizedReadError::LockTimeout(WATERMARK_LOCK_TIMEOUT))?;
        tokio::time::timeout(timeout, read)
            .await
            .map_err(|_| SynchronizedReadError::ReadTimeout(timeout))
    }

    /// Publishes an indexer event to the event bus
    ///
    /// This should be called after successfully processing a database update
    /// for accounts or channels.
    ///
    /// # Arguments
    ///
    /// * `event` - The indexer event to broadcast (AccountUpdated or ChannelUpdated)
    ///
    /// # Returns
    ///
    /// `true` if the event was broadcast or nobody is subscribed, `false` if the channel is closed
    pub fn publish_event(&self, event: IndexerEvent) -> bool {
        let published = !matches!(
            self.event_bus.try_broadcast(Arc::new(PublishedEvent::new(event))),
            Err(TrySendError::Closed(_))
        );
        #[cfg(all(feature = "telemetry", not(test)))]
        if let Some(metric) = METRIC_EVENT_BUS_FILL_RATIO.as_ref() {
            metric.set(self.event_bus_fill_ratio());
        }
        published
    }

    /// Number of events on the bus that the slowest subscriber has not read yet
    pub fn event_bus_len(&self) -> usize {
        self.event_bus.len()
    }

    /// Fill of the event bus: [`Self::event_bus_len`] over the bus capacity, between 0 and 1
    ///
    /// Reaching 1 means the slowest subscriber is about to lose events.
    pub fn event_bus_fill_ratio(&self) -> f64 {
        match self.event_bus.capacity() {
            0 => 0.0,
            capacity => self.event_bus.len() as f64 / capacity as f64,
        }
    }

    /// Subscribes to the event bus
    ///
    /// Creates a new receiver that will receive all future indexer events.
    /// This should be called while holding the watermark lock to ensure
    /// proper synchronization.
    ///
    /// # Returns
    ///
    /// A receiver for indexer events
    pub fn subscribe_to_events(&self) -> Receiver<Arc<PublishedEvent>> {
        // Get a fresh receiver from the sender to avoid inheriting backlog
        self.event_bus.new_receiver()
    }

    /// Signals all subscriptions to shut down due to reorg
    ///
    /// This should be called when a blockchain reorganization is detected.
    /// All active subscriptions will terminate, forcing clients to reconnect
    /// and re-establish state.
    ///
    /// # Returns
    ///
    /// `true` if the signal was broadcast successfully, `false` if the channel is closed
    pub fn signal_shutdown(&self) -> bool {
        self.reorg_epoch.fetch_add(1, Ordering::Relaxed);
        self.shutdown_signal.try_broadcast(()).is_ok()
    }

    /// Returns how many reorganizations have been signaled.
    ///
    /// The indexer returns to block numbers it has already indexed when it handles a
    /// reorganization. Together with the epoch, a block number still identifies one state of the
    /// index, which is what anything derived from "the state at block N" has to be keyed by.
    /// Read it while holding the watermark lock to pair it with a watermark.
    pub fn reorg_epoch(&self) -> u64 {
        self.reorg_epoch.load(Ordering::Relaxed)
    }

    /// Records that a block's writes completed but updating the indexed block failed.
    ///
    /// The watermark stays behind the writes of such a block until a later block moves it, so a
    /// snapshot taken from it must not be reused as if the block had been marked.
    pub fn mark_indexed_block_update_failed(&self) {
        self.failed_indexed_block_updates.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns how many blocks completed their writes but failed to update the indexed block.
    ///
    /// Read it while holding the watermark lock to pair it with a watermark.
    pub fn failed_indexed_block_updates(&self) -> u64 {
        self.failed_indexed_block_updates.load(Ordering::Relaxed)
    }

    /// Subscribes to shutdown signals
    ///
    /// Creates a receiver that will be notified when a shutdown is signaled.
    /// Subscriptions should monitor this receiver and terminate gracefully
    /// when a signal is received.
    ///
    /// # Returns
    ///
    /// A receiver for shutdown signals
    pub fn subscribe_to_shutdown(&self) -> Receiver<()> {
        // Get a fresh receiver from the sender to avoid inheriting backlog
        self.shutdown_signal.new_receiver()
    }

    /// Returns the current Safe filter epoch.
    /// Reports a Safe that needs an owner snapshot and wakes the refresh task.
    pub fn mark_safe_owner_snapshot_pending(&self, safe_address: Address) {
        if let Ok(mut pending) = self.safe_owner_sync.pending.lock() {
            pending.insert(safe_address);
        }
        if let Ok(mut unsynced) = self.safe_owner_sync.unsynced.lock() {
            unsynced.insert(safe_address);
        }
        self.safe_owner_sync.wakeup.notify_one();
    }

    /// Remembers that the `SafeDeployed` announcement of the Safe is held back until its owner snapshot is stored.
    pub fn mark_safe_awaiting_deployment_announcement(&self, safe_address: Address) {
        if let Ok(mut awaiting) = self.safe_owner_sync.awaiting_announcement.lock() {
            awaiting.insert(safe_address);
        }
    }

    /// Publishes `SafeDeployed` for the Safe if its announcement was held back, and clears the flag.
    ///
    /// Returns whether an announcement was made. Called once the owner snapshot of the Safe is stored, so
    /// subscribers read the owners and threshold from the database.
    pub fn announce_safe_deployed_if_awaiting(&self, safe_address: Address) -> bool {
        let was_awaiting = self
            .safe_owner_sync
            .awaiting_announcement
            .lock()
            .map(|mut awaiting| awaiting.remove(&safe_address))
            .unwrap_or(false);
        if was_awaiting {
            self.publish_event(IndexerEvent::SafeDeployed(safe_address));
        }
        was_awaiting
    }

    /// Records that a snapshot of the Safe has been stored.
    pub fn mark_safe_owner_snapshot_synced(&self, safe_address: Address) {
        if let Ok(mut unsynced) = self.safe_owner_sync.unsynced.lock() {
            unsynced.remove(&safe_address);
        }
    }

    /// Whether the Safe has an owner snapshot that was requested and is not stored yet.
    pub fn is_safe_owner_snapshot_unsynced(&self, safe_address: Address) -> bool {
        self.safe_owner_sync
            .unsynced
            .lock()
            .map(|unsynced| unsynced.contains(&safe_address))
            .unwrap_or(false)
    }

    /// Number of Safes whose owner snapshot has been requested and not stored yet.
    pub fn unsynced_safe_owner_snapshots(&self) -> usize {
        self.safe_owner_sync
            .unsynced
            .lock()
            .map(|unsynced| unsynced.len())
            .unwrap_or(0)
    }

    /// Takes the Safes reported since the last call.
    pub fn take_pending_safe_owner_snapshots(&self) -> Vec<Address> {
        self.safe_owner_sync
            .pending
            .lock()
            .map(|mut pending| pending.drain().collect())
            .unwrap_or_default()
    }

    /// Resolves when a Safe has been reported (a report made before the call is not lost).
    pub async fn safe_owner_snapshot_reported(&self) {
        self.safe_owner_sync.wakeup.notified().await;
    }

    /// Records that an owner or threshold event of the Safe was processed at `block`.
    pub fn record_safe_owner_event(&self, safe_address: Address, block: u64) {
        if let Ok(mut blocks) = self.safe_owner_sync.event_blocks.lock() {
            let entry = blocks.entry(safe_address).or_insert(block);
            *entry = (*entry).max(block);
        }
    }

    /// Highest block of an owner or threshold event processed for the Safe since the last snapshot read
    /// that covered it.
    pub fn safe_owner_event_block(&self, safe_address: Address) -> Option<u64> {
        self.safe_owner_sync
            .event_blocks
            .lock()
            .ok()
            .and_then(|blocks| blocks.get(&safe_address).copied())
    }

    /// Forgets the recorded events of the Safe up to and including `block` (they are covered by a stored
    /// snapshot pinned at `block`).
    pub fn clear_safe_owner_events_up_to(&self, safe_address: Address, block: u64) {
        if let Ok(mut blocks) = self.safe_owner_sync.event_blocks.lock() {
            if blocks.get(&safe_address).is_some_and(|recorded| *recorded <= block) {
                blocks.remove(&safe_address);
            }
        }
    }

    /// Reports a Safe whose module is not known and wakes the module lookup task.
    pub fn mark_safe_module_lookup_pending(&self, safe_address: Address) {
        if let Ok(mut pending) = self.safe_module_sync.pending.lock() {
            pending.insert(safe_address);
        }
        self.safe_module_sync.wakeup.notify_one();
    }

    /// Takes the Safes reported for a module lookup since the last call.
    pub fn take_pending_safe_module_lookups(&self) -> Vec<Address> {
        self.safe_module_sync
            .pending
            .lock()
            .map(|mut pending| pending.drain().collect())
            .unwrap_or_default()
    }

    /// Resolves when a Safe has been reported for a module lookup (a report made before the call is not lost).
    pub async fn safe_module_lookup_reported(&self) {
        self.safe_module_sync.wakeup.notified().await;
    }

    pub fn safe_filter_epoch(&self) -> u64 {
        self.safe_filter_epoch.load(Ordering::Relaxed)
    }

    /// Marks the current Safe filter set as stale and returns the new epoch.
    pub fn mark_safe_filters_dirty(&self) -> u64 {
        self.safe_filter_epoch.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Returns a handle to the post-finality verification status of the process.
    ///
    /// The handle shares its flag with this state, so all handles see the same value.
    pub fn verification_status(&self) -> VerificationStatus {
        self.verification_status.clone()
    }

    /// Returns whether post-finality verification found a mismatch.
    pub fn verification_failed(&self) -> bool {
        self.verification_status.failed()
    }

    /// Records that post-finality verification found a mismatch.
    ///
    /// The flag is sticky. Only a process restart clears it.
    pub fn mark_verification_failed(&self) {
        self.verification_status.mark_failed();
    }
}

impl Default for IndexerState {
    fn default() -> Self {
        Self::new(1000, 10)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[tokio::test]
    async fn test_indexer_state_coordination_locks() {
        let state = IndexerState::default();

        // Test that we can acquire write lock
        let write_guard = state.acquire_processing_lock().await;
        drop(write_guard);

        // Test that we can acquire read lock
        let read_guard = state.acquire_watermark_lock().await;
        drop(read_guard);
    }

    #[tokio::test]
    async fn test_read_synchronized_returns_the_result_of_the_read() {
        let state = IndexerState::default();

        let result = state.read_synchronized(Duration::from_secs(1), async { 42 }).await;

        assert_eq!(result.ok(), Some(42));
    }

    #[tokio::test]
    async fn test_read_synchronized_gives_up_and_releases_the_lock_when_the_read_stalls() {
        let state = IndexerState::default();

        let result = state
            .read_synchronized(Duration::from_millis(20), std::future::pending::<()>())
            .await;

        assert!(result.is_err());

        // Block processing must be able to continue right away
        let processing = tokio::time::timeout(Duration::from_millis(100), state.acquire_processing_lock()).await;
        assert!(processing.is_ok());
    }

    #[tokio::test]
    async fn test_read_synchronized_gives_up_when_the_processing_lock_is_held() {
        let state = IndexerState::default();
        let processing = state.acquire_processing_lock().await;
        let read_ran = Arc::new(AtomicBool::new(false));
        let read_ran_in_read = read_ran.clone();

        let result = tokio::time::timeout(
            WATERMARK_LOCK_TIMEOUT * 2,
            state.read_synchronized(Duration::from_secs(1), async move {
                read_ran_in_read.store(true, Ordering::SeqCst);
            }),
        )
        .await
        .expect("the read must give up on the lock within its deadline");

        assert!(result.is_err(), "a held processing lock must time the read out");
        assert!(
            !read_ran.load(Ordering::SeqCst),
            "the read must not run without the watermark lock"
        );

        drop(processing);
    }

    #[tokio::test]
    async fn test_event_bus_publish_subscribe() {
        let state = IndexerState::default();

        // Subscribe before publishing
        let mut receiver = state.subscribe_to_events();

        // Create a test account
        let test_account = blokli_api_types::Account {
            keyid: 42,
            chain_key: "0x1234".to_string(),
            packet_key: "peer123".to_string(),
            safe_address: None,
            multi_addresses: vec![],
        };

        // Publish an event
        let event = IndexerEvent::AccountUpdated(test_account.clone());
        state.publish_event(event);

        // Receive the event
        let received = receiver.recv().await.unwrap();
        match received.event() {
            IndexerEvent::AccountUpdated(account) => assert_eq!(account.keyid, 42),
            _ => panic!("Expected AccountUpdated event"),
        }
    }

    #[tokio::test]
    async fn test_published_event_carries_its_publish_time() {
        let state = IndexerState::default();
        let mut receiver = state.subscribe_to_events();

        let before = Instant::now();
        state.publish_event(IndexerEvent::KeyBindingFeeUpdated(blokli_api_types::TokenValueString(
            "1".to_string(),
        )));
        let after = Instant::now();

        let received = receiver.recv().await.unwrap();
        assert!(received.published_at >= before && received.published_at <= after);
    }

    #[tokio::test]
    async fn test_event_bus_fill_follows_the_slowest_subscriber() {
        let state = IndexerState::new(4, 4);
        let mut receiver = state.subscribe_to_events();
        assert_eq!(state.event_bus_len(), 0);

        for _ in 0..2 {
            state.publish_event(IndexerEvent::KeyBindingFeeUpdated(blokli_api_types::TokenValueString(
                "1".to_string(),
            )));
        }
        assert_eq!(state.event_bus_len(), 2);
        assert_eq!(state.event_bus_fill_ratio(), 0.5);

        receiver.recv().await.unwrap();
        receiver.recv().await.unwrap();
        assert_eq!(state.event_bus_len(), 0);
        assert_eq!(state.event_bus_fill_ratio(), 0.0);
    }

    #[tokio::test]
    async fn test_shutdown_signal() {
        let state = IndexerState::default();

        // Subscribe to shutdown
        let mut receiver = state.subscribe_to_shutdown();

        // Signal shutdown
        state.signal_shutdown();

        // Receive shutdown signal
        assert!(receiver.recv().await.is_ok());
    }

    #[test]
    fn test_reorg_epoch_advances_with_every_shutdown_signal() {
        let state = IndexerState::default();
        assert_eq!(state.reorg_epoch(), 0);

        state.signal_shutdown();
        assert_eq!(state.reorg_epoch(), 1);

        state.signal_shutdown();
        assert_eq!(state.reorg_epoch(), 2);
    }

    #[test]
    fn test_reorg_epoch_is_shared_between_clones() {
        let state = IndexerState::default();
        let clone = state.clone();

        state.signal_shutdown();

        assert_eq!(clone.reorg_epoch(), 1);
    }

    #[test]
    fn test_failed_indexed_block_updates_start_at_zero_and_increment() {
        let state = IndexerState::default();
        assert_eq!(state.failed_indexed_block_updates(), 0);

        state.mark_indexed_block_update_failed();
        assert_eq!(state.failed_indexed_block_updates(), 1);

        state.mark_indexed_block_update_failed();
        assert_eq!(state.failed_indexed_block_updates(), 2);
    }

    #[tokio::test]
    async fn test_multiple_subscribers() {
        let state = IndexerState::default();

        // Create multiple subscribers
        let mut receiver1 = state.subscribe_to_events();
        let mut receiver2 = state.subscribe_to_events();

        // Create a test account
        let test_account = blokli_api_types::Account {
            keyid: 123,
            chain_key: "0xabcd".to_string(),
            packet_key: "peer456".to_string(),
            safe_address: None,
            multi_addresses: vec![],
        };

        // Publish event
        let event = IndexerEvent::AccountUpdated(test_account.clone());
        assert!(state.publish_event(event));

        // Verify both received the event
        match receiver1.recv().await.unwrap().event() {
            IndexerEvent::AccountUpdated(account) => assert_eq!(account.keyid, 123),
            _ => panic!("Expected AccountUpdated event"),
        }

        match receiver2.recv().await.unwrap().event() {
            IndexerEvent::AccountUpdated(account) => assert_eq!(account.keyid, 123),
            _ => panic!("Expected AccountUpdated event"),
        }
    }

    #[test]
    fn test_safe_filter_epoch_increments() {
        let state = IndexerState::default();

        assert_eq!(state.safe_filter_epoch(), 0);
        assert_eq!(state.mark_safe_filters_dirty(), 1);
        assert_eq!(state.safe_filter_epoch(), 1);
        assert_eq!(state.mark_safe_filters_dirty(), 2);
        assert_eq!(state.safe_filter_epoch(), 2);
    }
}
