//! GraphQL subscription root and resolver implementations

use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use async_broadcast::Receiver;
use async_graphql::{Context, ID, Result, Subscription};
use async_stream::{stream, try_stream};
use blokli_api_types::{
    Account, Channel, ChannelStateCursor, ChannelStatePosition, ChannelUpdate, CurvyCommittedNote,
    CurvyCommittedNullifier, CurvyEventPosition, CurvyPendingNote, OpenedChannelsGraphEntry, RedeemTicketDetails, Safe,
    SafeHoprApproval, ServiceRegistryConfig, ServiceTypeUpdate, ServiceTypeUpdateKind, ServiceUpdate,
    ServiceUpdateKind, TicketParameters, TokenValueString, Transaction, UInt64,
};
use blokli_chain_api::transaction_store::{
    TransactionEvent, TransactionStatus as StoreTransactionStatus, TransactionStore,
};
use blokli_chain_indexer::{
    IndexerState,
    state::{IndexerEvent, PublishedEvent, RedeemTicketDetailsInfo, SynchronizedReadError},
};
use blokli_chain_rpc::{HoprIndexerRpcOperations, ReqwestClient, rpc::RpcOperations};
use blokli_chain_types::ContractAddresses;
use blokli_db_entity::{
    chain_info,
    chain_info::Entity as ChainInfoEntity,
    channel, channel_state,
    conversions::{
        account_aggregation::{fetch_accounts_by_keyids, fetch_accounts_with_filters},
        safe_aggregation::{CurrentSafe, fetch_safe_by_address, fetch_safe_threshold_by_address},
        service_aggregation::{fetch_service_entries_page_at, fetch_service_types, fetch_service_types_by_id},
    },
    curvy_committed_note, curvy_committed_nullifier, curvy_pending_note, hopr_node_safe_registration,
    prelude::ServiceRegistryConfig as ServiceRegistryConfigEntity,
};
use chrono::Utc;
use futures::{Stream, StreamExt, pin_mut};
use hopr_bindings::exports::alloy::hex;
use hopr_types::{
    internal::prelude::ServiceType,
    primitive::{
        prelude::HoprBalance as PrimitiveHoprBalance,
        primitives::Address,
        traits::{IntoEndian, ToHex},
    },
};
use rand::seq::SliceRandom;
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, ExprTrait, QueryFilter, QueryOrder, QuerySelect, Select,
    sea_query::{Alias, Expr, Order, Query, SubQueryStatement},
};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::{
    SYNCHRONIZED_READ_TIMEOUT,
    conversions::{
        service_entry_from_aggregate, service_registry_config_from_model, service_type_from_aggregate,
        transaction_from_record,
    },
    curvy::{self, CurvyEventTable},
    errors, metrics,
    query::owners_for_safe,
    readiness::{ReadinessChecker, ReadinessState},
    snapshot::{SnapshotLimiter, SnapshotPoint, SubscriptionSnapshots},
    validation::{parse_service_type, validate_eth_address},
};

/// The `initial` allowance of `safe`, then each different value approved by the Safe, until shutdown or bus closure.
///
/// A shutdown during the first read ends the stream before anything is sent. Events published during the read
/// wait in the receiver, so a read slower than the bus capacity ends the stream with SUBSCRIPTION_LAGGED.
fn safe_allowance_stream(
    safe: Address,
    initial: impl Future<Output = Result<PrimitiveHoprBalance>> + Send + 'static,
    mut events: Receiver<Arc<PublishedEvent>>,
    mut shutdown: Receiver<()>,
) -> impl Stream<Item = Result<PrimitiveHoprBalance>> {
    try_stream! {
        let initial = tokio::select! {
            biased;
            _ = shutdown.recv() => None,
            read = initial => Some(read),
        };
        let Some(initial) = initial else { return };
        let mut last = initial?;
        yield last;

        loop {
            let event = tokio::select! {
                biased;
                _ = shutdown.recv() => Ok(None),
                event = events.recv() => match event {
                    Ok(event) => Ok(Some(event)),
                    Err(async_broadcast::RecvError::Closed) => Ok(None),
                    Err(async_broadcast::RecvError::Overflowed(missed)) => {
                        metrics::add_events_lost(missed);
                        Err(errors::graphql_subscription_lagged_error("safeHoprApproval", missed))
                    }
                },
            }?;
            let Some(event) = event else { break };
            if let IndexerEvent::SafeHoprAllowanceUpdated { safe: updated, allowance } = *event.event()
                && updated == safe
                && allowance != last
            {
                last = allowance;
                metrics::observe_emit_latency(Some(event.published_at));
                yield allowance;
            }
        }
    }
}

/// Builds the error for a synchronized read that gave up, keeping a busy indexer apart from a slow read
fn synchronized_read_timed_out(operation: &str, error: SynchronizedReadError) -> async_graphql::Error {
    errors::graphql_error(errors::synchronized_read_failed(operation, error))
}

/// Runs the database load of a snapshot once the limiter admits it
///
/// Every multi-row load a subscription starts with goes through here, so that subscriptions
/// arriving together queue for the database instead of each taking a connection at once. A Curvy
/// history reads one page at a time under the same limiter and releases it before yielding the
/// rows.
async fn load_snapshot<T>(limiter: &SnapshotLimiter, load: impl Future<Output = Result<T>>) -> Result<T> {
    let _permit = limiter.acquire().await.map_err(errors::graphql_error)?;
    load.await
}

/// Waits for a Phase 1 load, returning `None` when a reorganization ends the subscription first
async fn load_phase1<T>(
    load: impl Future<Output = Result<T>>,
    shutdown_receiver: &mut Receiver<()>,
) -> Option<Result<T>> {
    tokio::pin!(load);
    loop {
        tokio::select! {
            biased;
            shutdown_result = shutdown_receiver.recv() => {
                match shutdown_result {
                    Ok(_) => {
                        info!("Subscription shutting down due to reorg");
                        return None;
                    }
                    Err(async_broadcast::RecvError::Closed) => {
                        warn!("Shutdown channel closed");
                        return None;
                    }
                    Err(async_broadcast::RecvError::Overflowed(n)) => {
                        warn!("Shutdown signal overflowed, missed {} signals", n);
                    }
                }
            }
            result = &mut load => return Some(result),
        }
    }
}

/// Tells whether a reorganization is already waiting before a Phase 1 row is emitted
fn phase1_shutdown_requested(shutdown_receiver: &mut Receiver<()>) -> bool {
    match shutdown_receiver.try_recv() {
        Err(async_broadcast::TryRecvError::Empty) => false,
        Ok(_) => {
            info!("Subscription shutting down due to reorg");
            true
        }
        Err(async_broadcast::TryRecvError::Closed) => {
            warn!("Shutdown channel closed");
            true
        }
        Err(async_broadcast::TryRecvError::Overflowed(n)) => {
            warn!("Shutdown signal overflowed, missed {} signals", n);
            true
        }
    }
}

/// Returns the positions of `len` rows in random order
///
/// Snapshots are emitted in random order so that clients do not come to rely on one. A shared
/// snapshot cannot be shuffled in place, hence the order is drawn separately per subscription.
fn shuffled_order(len: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    order.shuffle(&mut rand::rng());
    order
}

/// Captures the current registry-wide configuration and subscribes to later changes atomically.
///
/// The indexer takes the corresponding write lock while committing a block and publishing its
/// events. Reading the singleton row and registering both receivers while holding this read lock
/// therefore gives the stream a stable initial value followed by every later update.
async fn capture_service_registry_config_synchronized(
    indexer_state: &IndexerState,
    db: &DatabaseConnection,
) -> Result<(ServiceRegistryConfig, Receiver<Arc<PublishedEvent>>, Receiver<()>)> {
    indexer_state
        .read_synchronized(SYNCHRONIZED_READ_TIMEOUT, async {
            let model = ServiceRegistryConfigEntity::find()
                .one(db)
                .await
                .map_err(|e| {
                    async_graphql::Error::new(errors::messages::query_error("service registry config query", e))
                })?
                .ok_or_else(|| {
                    async_graphql::Error::new(errors::messages::not_found(
                        "service_registry_config",
                        "not initialized",
                    ))
                })?;
            let config = service_registry_config_from_model(model).map_err(|e| async_graphql::Error::new(e.message))?;

            let event_receiver = indexer_state.subscribe_to_events();
            let shutdown_receiver = indexer_state.subscribe_to_shutdown();

            Ok((config, event_receiver, shutdown_receiver))
        })
        .await
        .map_err(|error| synchronized_read_timed_out("service registry config query", error))?
}

async fn query_service_entries_at_watermark(
    db: &DatabaseConnection,
    watermark: &Watermark,
    service_type: Option<&[u8]>,
    node: Option<&[u8]>,
) -> Result<Vec<ServiceUpdate>> {
    let mut cursor = None;
    let mut updates = Vec::new();
    loop {
        let page = fetch_service_entries_page_at(db, service_type, node, watermark.block, cursor, 1000)
            .await
            .map_err(|e| async_graphql::Error::new(errors::messages::query_error("service snapshot", e)))?;
        for entry in page.entries {
            let entry = service_entry_from_aggregate(entry).map_err(|e| async_graphql::Error::new(e.message))?;
            updates.push(ServiceUpdate {
                kind: ServiceUpdateKind::Registered,
                service_type: entry.service_type.clone(),
                node: entry.node.clone(),
                entry: Some(entry),
            });
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(updates);
        }
    }
}

async fn capture_service_types_synchronized(
    indexer_state: &IndexerState,
    db: &DatabaseConnection,
    service_type: Option<&ServiceType>,
) -> Result<(Vec<ServiceTypeUpdate>, Receiver<Arc<PublishedEvent>>, Receiver<()>)> {
    indexer_state
        .read_synchronized(SYNCHRONIZED_READ_TIMEOUT, async {
            let aggregates = match service_type {
                Some(service_type) => fetch_service_types_by_id(db, &[service_type.as_ref().to_vec()]).await,
                None => fetch_service_types(db).await,
            }
            .map_err(|e| async_graphql::Error::new(errors::messages::query_error("service type snapshot", e)))?;

            let mut initial = Vec::with_capacity(aggregates.len());
            for aggregate in aggregates {
                let config =
                    service_type_from_aggregate(aggregate).map_err(|e| async_graphql::Error::new(e.message))?;
                initial.push(ServiceTypeUpdate {
                    kind: ServiceTypeUpdateKind::Registered,
                    service_type: Some(config.service_type.clone()),
                    config: Some(config),
                    registry_config: None,
                });
            }

            Ok((
                initial,
                indexer_state.subscribe_to_events(),
                indexer_state.subscribe_to_shutdown(),
            ))
        })
        .await
        .map_err(|error| synchronized_read_timed_out("service type snapshot", error))?
}

/// Watermark representing the last fully processed blockchain position
///
/// This marks a point in the blockchain (block, transaction, log) that has been
/// completely processed by the indexer. All events up to and including this position
/// are guaranteed to be in the database.
#[derive(Debug, Clone, Copy)]
pub struct Watermark {
    /// Last indexed block number
    pub block: i64,
    /// Last indexed transaction index within the block
    pub tx_index: i64,
    /// Last indexed log index within the transaction
    pub log_index: i64,
}

/// Captures the current watermark synchronized with event bus subscription
///
/// This function is the critical synchronization point that prevents race conditions
/// in the 2-phase subscription model. It:
/// 1. Acquires read lock from IndexerState (waits for any in-progress block processing)
/// 2. Reads the current watermark from the database
/// 3. Subscribes to the event bus (while holding the lock)
/// 4. Returns watermark + receivers
///
/// By holding the read lock during steps 2-3, we guarantee that:
/// - No block processing can start between reading watermark and subscribing
/// - All events after the watermark will be received via the event bus
/// - No events can be missed or duplicated
///
/// # Arguments
///
/// * `indexer_state` - Shared indexer state for coordination
/// * `db` - Database connection for querying watermark
///
/// # Returns
///
/// Tuple of (watermark, event_receiver, shutdown_receiver)
async fn capture_watermark_synchronized(
    indexer_state: &IndexerState,
    db: &DatabaseConnection,
) -> Result<(Watermark, Receiver<Arc<PublishedEvent>>, Receiver<()>)> {
    capture_snapshot_point_synchronized(indexer_state, db)
        .await
        .map(|(watermark, _, event_receiver, shutdown_receiver)| (watermark, event_receiver, shutdown_receiver))
}

/// Captures the watermark like [`capture_watermark_synchronized`], together with the
/// [`SnapshotPoint`] it belongs to
///
/// The point is what a snapshot shared between subscriptions is keyed by. It is read under the
/// same lock as the watermark: a reorganization signaled in between would otherwise pair the
/// block of one fork with the epoch of the next.
async fn capture_snapshot_point_synchronized(
    indexer_state: &IndexerState,
    db: &DatabaseConnection,
) -> Result<(Watermark, SnapshotPoint, Receiver<Arc<PublishedEvent>>, Receiver<()>)> {
    // Acquire read lock - this waits for any in-progress block processing to complete.
    // The read is bounded: the indexer cannot process a block while the lock is held.
    indexer_state
        .read_synchronized(SYNCHRONIZED_READ_TIMEOUT, async {
            // Query the current watermark from chain_info table
            let chain_info = ChainInfoEntity::find()
                .one(db)
                .await
                .map_err(|e| async_graphql::Error::new(errors::messages::query_error("chain_info query", e)))?
                .ok_or_else(|| {
                    async_graphql::Error::new(errors::messages::not_found("chain_info", "not initialized"))
                })?;

            let watermark = Watermark {
                block: chain_info.last_indexed_block,
                tx_index: chain_info.last_indexed_tx_index.unwrap_or(0),
                log_index: chain_info.last_indexed_log_index.unwrap_or(0),
            };

            // Subscribe to event bus and shutdown signal while still holding the lock
            // This ensures no events can be published between reading watermark and subscribing
            let event_receiver = indexer_state.subscribe_to_events();
            let shutdown_receiver = indexer_state.subscribe_to_shutdown();

            let point = SnapshotPoint {
                reorg_epoch: indexer_state.reorg_epoch(),
                block: watermark.block,
                tx_index: watermark.tx_index,
                log_index: watermark.log_index,
                failed_indexed_block_updates: indexer_state.failed_indexed_block_updates(),
            };

            // Lock is automatically released when the synchronized read returns
            Ok((watermark, point, event_receiver, shutdown_receiver))
        })
        .await
        .map_err(|error| synchronized_read_timed_out("chain_info query", error))?
}

/// Queries all non-closed channels at a specific watermark
///
/// This implements the Phase 1 historical snapshot by querying all channels
/// that were open or pending-to-close at the watermark position, using the latest
/// state of each channel published up to the watermark block.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `watermark` - Point in time to query channels at
///
/// # Returns
///
/// Vector of ChannelUpdate objects with complete channel and account information
async fn query_channels_at_watermark(db: &DatabaseConnection, watermark: &Watermark) -> Result<Vec<ChannelUpdate>> {
    // Only the latest state of each channel is read; CLOSED channels (status 0) are left out
    let non_closed = latest_channel_states(
        db,
        watermark,
        Condition::all(),
        Condition::all().add(channel_state::Column::Status.ne(0)),
    )
    .await?;

    channel_updates_from_states(db, non_closed).await
}

/// Maximum number of channel state ids bound into one query, well below the bind parameter limits of
/// PostgreSQL (65535) and SQLite (32766)
const CHANNEL_STATE_ID_CHUNK: usize = 10_000;

/// Reads the latest state, published up to `watermark`, of each channel matching `channels`, together
/// with its channel, keeping the states that match `states`
///
/// The latest state ids are resolved first, with a correlated top-one subquery per channel served by
/// `idx_channel_state_position`, and the states are then fetched by primary key. The cost therefore
/// follows the number of channels rather than the length of their state history: in a single statement
/// PostgreSQL hash-joins the ids against the whole `channel_state` table instead. A channel's states
/// have unique positions, so the position alone orders them.
async fn latest_channel_states(
    db: &DatabaseConnection,
    watermark: &Watermark,
    channels: Condition,
    states: Condition,
) -> Result<Vec<(channel::Model, channel_state::Model)>> {
    let latest = Alias::new("latest_channel_state");
    let latest_state_id = Query::select()
        .column((latest.clone(), channel_state::Column::Id))
        .from_as(channel_state::Entity, latest.clone())
        .and_where(
            Expr::col((latest.clone(), channel_state::Column::ChannelId))
                .equals((channel::Entity, channel::Column::Id)),
        )
        .and_where(Expr::col((latest.clone(), channel_state::Column::PublishedBlock)).lte(watermark.block))
        .order_by((latest.clone(), channel_state::Column::PublishedBlock), Order::Desc)
        .order_by((latest.clone(), channel_state::Column::PublishedTxIndex), Order::Desc)
        .order_by((latest, channel_state::Column::PublishedLogIndex), Order::Desc)
        .limit(1)
        .to_owned();

    // A channel without any state up to the watermark yields NULL
    let latest_state_ids: Vec<i64> = channel::Entity::find()
        .select_only()
        .expr(Expr::from(SubQueryStatement::from(latest_state_id)))
        .filter(channels)
        .into_tuple::<Option<i64>>()
        .all(db)
        .await
        .map_err(|e| async_graphql::Error::new(errors::messages::query_error("channel_state id query", e)))?
        .into_iter()
        .flatten()
        .collect();

    let mut latest_states = Vec::with_capacity(latest_state_ids.len());
    for ids in latest_state_ids.chunks(CHANNEL_STATE_ID_CHUNK) {
        let rows = channel_state::Entity::find()
            .filter(channel_state::Column::Id.is_in(ids.iter().copied()))
            .filter(states.clone())
            .find_also_related(channel::Entity)
            .all(db)
            .await
            .map_err(|e| async_graphql::Error::new(errors::messages::query_error("channel_state query", e)))?;
        latest_states.extend(
            rows.into_iter()
                .filter_map(|(state, channel)| channel.map(|channel| (channel, state))),
        );
    }

    Ok(latest_states)
}

/// Queries the latest state of every channel that changed after `after`, up to the watermark
///
/// This is phase 1 of a resumed graph subscription. Unlike the snapshot, closed channels are included: a client
/// that resumes must also learn about channels that closed while it was disconnected.
///
/// The result is ordered by the position of each channel's latest state, oldest first, so a client cut off part
/// way can resume from the cursor of the last entry it received without skipping any channel.
async fn query_channel_changes_after(
    db: &DatabaseConnection,
    after: &Watermark,
    until: &Watermark,
) -> Result<Vec<ChannelUpdate>> {
    // A correlated top-one query works on both PostgreSQL and SQLite. Apply the watermark inside it so
    // a newer state committed during phase 1 cannot hide the state that belongs to this resume window.
    let latest = Alias::new("latest_channel_state");
    let latest_state_id = Query::select()
        .column((latest.clone(), channel_state::Column::Id))
        .from_as(channel_state::Entity, latest.clone())
        .and_where(
            Expr::col((latest.clone(), channel_state::Column::ChannelId))
                .equals((channel_state::Entity, channel_state::Column::ChannelId)),
        )
        .and_where(Expr::col((latest.clone(), channel_state::Column::PublishedBlock)).lte(until.block))
        .order_by((latest.clone(), channel_state::Column::PublishedBlock), Order::Desc)
        .order_by((latest.clone(), channel_state::Column::PublishedTxIndex), Order::Desc)
        .order_by((latest.clone(), channel_state::Column::PublishedLogIndex), Order::Desc)
        .order_by((latest, channel_state::Column::Id), Order::Desc)
        .limit(1)
        .to_owned();

    let changed_states = channel_state::Entity::find()
        .filter(channel_state::Column::Id.in_subquery(latest_state_id))
        .filter(position_after_condition(after))
        .filter(watermark_condition(until))
        .order_by_desc(channel_state::Column::PublishedBlock)
        .order_by_desc(channel_state::Column::PublishedTxIndex)
        .order_by_desc(channel_state::Column::PublishedLogIndex)
        .order_by_desc(channel_state::Column::Id)
        .all(db)
        .await
        .map_err(|e| async_graphql::Error::new(errors::messages::query_error("channel_state query", e)))?;

    // The database returns at most one state per channel; index them for the identity lookup.
    let mut state_map: HashMap<i64, channel_state::Model> = changed_states
        .into_iter()
        .map(|state| (state.channel_id, state))
        .collect();
    if state_map.is_empty() {
        return Ok(Vec::new());
    }

    let channels = channel::Entity::find()
        .filter(channel::Column::Id.is_in(state_map.keys().copied().collect::<Vec<_>>()))
        .all(db)
        .await
        .map_err(|e| async_graphql::Error::new(errors::messages::query_error("channels query", e)))?;

    let mut changed: Vec<_> = channels
        .into_iter()
        .filter_map(|channel| state_map.remove(&channel.id).map(|state| (channel, state)))
        .collect();
    changed.sort_by_key(|(_, state)| {
        (
            state.published_block,
            state.published_tx_index,
            state.published_log_index,
            state.id,
        )
    });

    channel_updates_from_states(db, changed).await
}

/// Builds the [`ChannelUpdate`] of each channel and state, fetching all their accounts in one batch
///
/// The order of `channels` is kept.
async fn channel_updates_from_states(
    db: &DatabaseConnection,
    channels: Vec<(channel::Model, channel_state::Model)>,
) -> Result<Vec<ChannelUpdate>> {
    if channels.is_empty() {
        return Ok(Vec::new());
    }

    // Collect all unique account IDs we need to fetch
    let mut account_ids: Vec<i64> = channels
        .iter()
        .flat_map(|(c, _)| vec![c.source, c.destination])
        .collect();
    account_ids.sort_unstable();
    account_ids.dedup();

    // Fetch accounts using the existing aggregation function
    let accounts_result = fetch_accounts_by_keyids(db, account_ids.clone())
        .await
        .map_err(|e| async_graphql::Error::new(errors::messages::query_error("accounts fetch", e)))?;

    // Build account map for quick lookup
    let account_map: HashMap<_, _> = accounts_result.into_iter().map(|a| (a.keyid, a)).collect();

    // Build ChannelUpdate objects
    let mut results = Vec::with_capacity(channels.len());
    for (channel, state) in channels {
        let source_account = account_map
            .get(&channel.source)
            .ok_or_else(|| async_graphql::Error::new(errors::messages::not_found("Source account", channel.source)))?;

        let dest_account = account_map.get(&channel.destination).ok_or_else(|| {
            async_graphql::Error::new(errors::messages::not_found("Destination account", channel.destination))
        })?;

        let position = ChannelStatePosition::from_published(
            state.published_block,
            state.published_tx_index,
            state.published_log_index,
        )
        .map_err(|e| {
            async_graphql::Error::new(errors::messages::conversion_error(
                "i64",
                "u64",
                format!(
                    "channel state position ({}, {}, {}) ({})",
                    state.published_block, state.published_tx_index, state.published_log_index, e
                ),
            ))
        })?;

        // Convert to GraphQL types
        let channel_gql = Channel {
            concrete_channel_id: channel.concrete_channel_id,
            source: channel.source,
            destination: channel.destination,
            balance: TokenValueString(PrimitiveHoprBalance::from_be_bytes(&state.balance).to_string()),
            status: state.status.into(),
            epoch: i32::try_from(state.epoch).map_err(|e| {
                async_graphql::Error::new(errors::messages::conversion_error(
                    "i64",
                    "i32",
                    format!("{} ({})", state.epoch, e),
                ))
            })?,
            ticket_index: blokli_api_types::UInt64(u64::try_from(state.ticket_index).map_err(|e| {
                async_graphql::Error::new(errors::messages::conversion_error(
                    "i64",
                    "u64",
                    format!("{} ({})", state.ticket_index, e),
                ))
            })?),
            closure_time: state.closure_time.map(|time| time.with_timezone(&Utc)),
        };

        let source_gql = Account {
            keyid: source_account.keyid,
            chain_key: source_account.chain_key.clone(),
            packet_key: source_account.packet_key.clone(),
            safe_address: source_account.safe_address.clone(),
            multi_addresses: source_account.multi_addresses.clone(),
        };

        let dest_gql = Account {
            keyid: dest_account.keyid,
            chain_key: dest_account.chain_key.clone(),
            packet_key: dest_account.packet_key.clone(),
            safe_address: dest_account.safe_address.clone(),
            multi_addresses: dest_account.multi_addresses.clone(),
        };

        results.push(ChannelUpdate {
            channel: channel_gql,
            source: source_gql,
            destination: dest_gql,
            position: Some(position),
        });
    }

    Ok(results)
}

/// Queries all channels at a specific watermark with optional filters
///
/// This implements the Phase 1 historical snapshot by querying all channels
/// matching the given filters that existed at the watermark position.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `watermark` - Point in time to query channels at
/// * `source_key_id` - Optional filter by source account ID
/// * `destination_key_id` - Optional filter by destination account ID
/// * `concrete_channel_id` - Optional filter by concrete channel ID
/// * `status` - Optional filter by channel status
///
/// # Returns
///
/// Vector of Channel objects matching the filters
async fn query_channels_at_watermark_with_filters(
    db: &DatabaseConnection,
    watermark: &Watermark,
    source_key_id: Option<i32>,
    destination_key_id: Option<i32>,
    concrete_channel_id: Option<String>,
    status: Option<blokli_api_types::ChannelStatus>,
) -> Result<Vec<Channel>> {
    // Convert i32 keyids to i64 for database queries
    let source_i64 = source_key_id.map(|k| k as i64);
    let dest_i64 = destination_key_id.map(|k| k as i64);

    // Convert GraphQL ChannelStatus to internal status code (i16)
    let status_code: Option<i16> = status.map(|s| s.into());

    // Select the channels to look at, then read only the latest state of each
    let mut channels = Condition::all();

    if let Some(src) = source_i64 {
        channels = channels.add(channel::Column::Source.eq(src));
    }

    if let Some(dst) = dest_i64 {
        channels = channels.add(channel::Column::Destination.eq(dst));
    }

    if let Some(ch_id) = concrete_channel_id.as_ref() {
        // Normalize channel ID by stripping 0x prefix
        let normalized_id = ch_id.strip_prefix("0x").unwrap_or(ch_id);
        channels = channels.add(channel::Column::ConcreteChannelId.eq(normalized_id.to_string()));
    }

    let mut states = Condition::all();
    if let Some(status_filter) = status_code {
        states = states.add(channel_state::Column::Status.eq(status_filter));
    }

    let channel_states = latest_channel_states(db, watermark, channels, states).await?;

    // Build result
    let mut results = Vec::with_capacity(channel_states.len());
    for (channel, state) in channel_states {
        // Convert to GraphQL Channel type
        let channel_gql = Channel {
            concrete_channel_id: channel.concrete_channel_id,
            source: channel.source,
            destination: channel.destination,
            balance: TokenValueString(PrimitiveHoprBalance::from_be_bytes(&state.balance).to_string()),
            status: state.status.into(),
            epoch: i32::try_from(state.epoch).map_err(|e| {
                async_graphql::Error::new(errors::messages::conversion_error(
                    "i64",
                    "i32",
                    format!("{} ({})", state.epoch, e),
                ))
            })?,
            ticket_index: UInt64(u64::try_from(state.ticket_index).map_err(|e| {
                async_graphql::Error::new(errors::messages::conversion_error(
                    "i64",
                    "u64",
                    format!("{} ({})", state.ticket_index, e),
                ))
            })?),
            closure_time: state.closure_time.map(|time| time.with_timezone(&Utc)),
        };

        results.push(channel_gql);
    }

    Ok(results)
}

/// Builds SeaORM condition for filtering channel_state by watermark
///
/// Creates a condition that matches all channel states published in blocks up to
/// and including the watermark block. The indexer processes blocks atomically —
/// all events from a block are committed before the watermark is advanced — so
/// block-level granularity is sufficient.
fn watermark_condition(watermark: &Watermark) -> Condition {
    Condition::all().add(channel_state::Column::PublishedBlock.lte(watermark.block))
}

/// Selects channel states published strictly after `after`, ordered by block, then transaction, then log
fn position_after_condition(after: &Watermark) -> Condition {
    Condition::any()
        .add(channel_state::Column::PublishedBlock.gt(after.block))
        .add(
            Condition::all()
                .add(channel_state::Column::PublishedBlock.eq(after.block))
                .add(channel_state::Column::PublishedTxIndex.gt(after.tx_index)),
        )
        .add(
            Condition::all()
                .add(channel_state::Column::PublishedBlock.eq(after.block))
                .add(channel_state::Column::PublishedTxIndex.eq(after.tx_index))
                .add(channel_state::Column::PublishedLogIndex.gt(after.log_index)),
        )
}

/// Turns a resume cursor from a client into a database position
fn cursor_to_watermark(cursor: ChannelStateCursor) -> Result<Watermark> {
    let convert = |value: UInt64| {
        i64::try_from(value.0).map_err(|_| {
            errors::graphql_error(errors::invalid_pagination("after exceeds the supported database range"))
        })
    };
    Ok(Watermark {
        block: convert(cursor.block)?,
        tx_index: convert(cursor.transaction_index)?,
        log_index: convert(cursor.log_index)?,
    })
}

/// Rejects a resume cursor from a block the indexer has not reached
///
/// Compared by block only: the indexer commits a block atomically before advancing the watermark, so a position
/// inside the watermark block is never ahead of the index.
fn ensure_cursor_not_ahead(after: &Watermark, watermark: &Watermark) -> Result<()> {
    if after.block > watermark.block {
        return Err(errors::cursor_ahead_of_index(after.block, watermark.block));
    }
    Ok(())
}

/// The cursor of the last snapshot entry: everything up to the watermark has been sent
fn watermark_position(watermark: &Watermark) -> Option<ChannelStatePosition> {
    ChannelStatePosition::from_published(watermark.block, watermark.tx_index, watermark.log_index)
        .inspect_err(|error| warn!(?watermark, %error, "failed to convert channel graph watermark to cursor"))
        .ok()
}

trait CurvyPositioned {
    fn position(&self) -> &CurvyEventPosition;
}

impl CurvyPositioned for CurvyPendingNote {
    fn position(&self) -> &CurvyEventPosition {
        &self.position
    }
}

impl CurvyPositioned for CurvyCommittedNote {
    fn position(&self) -> &CurvyEventPosition {
        &self.position
    }
}

impl CurvyPositioned for CurvyCommittedNullifier {
    fn position(&self) -> &CurvyEventPosition {
        &self.position
    }
}

/// Number of Curvy history rows loaded while holding one snapshot permit.
const CURVY_HISTORY_PAGE_SIZE: usize = 500;

/// Columns and row accessor that locate a Curvy history row in chain order
struct CurvyHistoryPosition<E: EntityTrait> {
    columns: [E::Column; 4],
    of: fn(&E::Model) -> [i64; 4],
}

/// Reads a Curvy history page by page, ordered by chain position
///
/// Each page acquires a snapshot permit, loads at most `page_size` rows into memory and releases
/// the permit and the connection before its rows are yielded. The next page starts strictly after
/// the last row of the previous one, and a page shorter than `page_size` ends the history.
fn curvy_history_stream<E, T, F>(
    limiter: SnapshotLimiter,
    db: DatabaseConnection,
    query: Select<E>,
    position: CurvyHistoryPosition<E>,
    page_size: usize,
    operation: &'static str,
    convert: F,
) -> impl Stream<Item = Result<T>>
where
    E: EntityTrait + 'static,
    E::Model: Send + 'static,
    T: Send + 'static,
    F: Fn(E::Model) -> std::result::Result<T, blokli_api_types::QueryFailedError> + Send + Sync + 'static,
{
    try_stream! {
        let CurvyHistoryPosition { columns, of } = position;
        let [block, transaction_index, log_index, event_item_index] = columns;
        let mut after: Option<[i64; 4]> = None;
        loop {
            let mut page_query = query.clone();
            if let Some([block_position, tx_position, log_position, item_position]) = after {
                page_query = page_query.filter(curvy::event_cursor_condition(
                    block,
                    transaction_index,
                    log_index,
                    event_item_index,
                    curvy::DatabaseEventCursor {
                        block: block_position,
                        transaction_index: tx_position,
                        log_index: log_position,
                        event_item_index: item_position,
                        block_hash: None,
                    },
                ));
            }

            let page = {
                let _permit = limiter.acquire().await.map_err(errors::graphql_error)?;
                page_query
                    .limit(u64::try_from(page_size).unwrap_or(u64::MAX))
                    .all(&db)
                    .await
                    .map_err(|error| errors::graphql_error(errors::query_failed(operation, error)))?
            };
            let page_len = page.len();
            let next_after = page.last().map(of);

            for model in page {
                yield convert(model).map_err(errors::graphql_error)?;
            }

            if page_len < page_size {
                break;
            }
            match next_after {
                Some(next_after) => after = Some(next_after),
                None => break,
            }
        }
    }
}

fn curvy_event_stream<T, H, F>(
    historical: H,
    mut event_receiver: Receiver<Arc<PublishedEvent>>,
    mut shutdown_receiver: Receiver<()>,
    start_block: Option<u64>,
    select: F,
) -> impl Stream<Item = Result<T>>
where
    T: CurvyPositioned + Send + 'static,
    H: Stream<Item = Result<T>> + Send + 'static,
    F: Fn(&IndexerEvent) -> Option<T> + Send + Sync + 'static,
{
    try_stream! {
        pin_mut!(historical);
        loop {
            let historical_event: Option<Result<T>> = tokio::select! {
                biased;
                shutdown_result = shutdown_receiver.recv() => {
                    match shutdown_result {
                        Ok(_) | Err(async_broadcast::RecvError::Closed) => return,
                        Err(async_broadcast::RecvError::Overflowed(count)) => {
                            Err(errors::graphql_subscription_lagged_error(
                                "Curvy subscription shutdown signal",
                                count,
                            ))
                        }
                    }
                }
                historical_event = historical.next() => Ok(historical_event),
            }?;
            match historical_event {
                Some(event) => yield event?,
                None => break,
            }
        }
        loop {
            let event = tokio::select! {
                biased;
                shutdown_result = shutdown_receiver.recv() => {
                    match shutdown_result {
                        Ok(_) | Err(async_broadcast::RecvError::Closed) => return,
                        Err(async_broadcast::RecvError::Overflowed(count)) => {
                            Err(errors::graphql_subscription_lagged_error(
                                "Curvy subscription shutdown signal",
                                count,
                            ))
                        }
                    }
                }
                event_result = event_receiver.recv() => {
                    match event_result {
                        Ok(event) => Ok(event),
                        Err(async_broadcast::RecvError::Closed) => return,
                        Err(async_broadcast::RecvError::Overflowed(count)) => {
                            metrics::add_events_lost(count);
                            Err(errors::graphql_subscription_lagged_error(
                                "Curvy subscription event bus",
                                count,
                            ))
                        }
                    }
                }
            }?;
            if let Some(selected) = select(event.event())
                && start_block.is_none_or(|start_block| selected.position().block.0 >= start_block)
            {
                metrics::observe_emit_latency(Some(event.published_at));
                yield selected;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct CurvyStartBlock {
    api: u64,
    database: i64,
}

fn curvy_start_block(from_block: Option<UInt64>) -> Result<Option<CurvyStartBlock>> {
    from_block
        .map(|block| {
            Ok(CurvyStartBlock {
                api: block.0,
                database: i64::try_from(block.0).map_err(|_| {
                    errors::graphql_error(errors::invalid_pagination(
                        "fromBlock exceeds the supported database range",
                    ))
                })?,
            })
        })
        .transpose()
}

/// fetch_channel_update is no longer needed - events now contain complete data
/// Root subscription type providing real-time updates via Server-Sent Events (SSE)
pub struct SubscriptionRoot;

#[Subscription]
impl SubscriptionRoot {
    /// Subscribe to the wxHOPR allowance an indexed Safe grants to the Channels contract.
    ///
    /// Emits the current allowance read from the chain, then each new value from the Safe's Approval logs (an
    /// explicit approve, or a Channels transferFrom that spends it). The chain read can be ahead of the indexer, so
    /// an older value may follow it briefly. A Safe that is not indexed is rejected with NOT_FOUND. Lag reports
    /// SUBSCRIPTION_LAGGED and ends the stream; a reorganization or shutdown also ends it.
    #[graphql(name = "safeHoprApproval")]
    async fn safe_hopr_approval(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Safe contract address (hexadecimal, with or without 0x prefix)")] address: String,
    ) -> Result<impl Stream<Item = Result<SafeHoprApproval>>> {
        validate_eth_address(&address)
            .map_err(|error| errors::graphql_error(errors::invalid_address_query_failed(error.message)))?;
        let safe = Address::from_hex(&address)
            .map_err(|error| errors::graphql_error(errors::invalid_address_query_failed(error.to_string())))?;
        let channels = ctx.data::<ContractAddresses>()?.channels;
        let rpc = ctx.data::<Arc<RpcOperations<ReqwestClient>>>()?.clone();
        let db = ctx.data::<DatabaseConnection>()?;
        let indexer_state = ctx.data::<IndexerState>()?;

        // The indexer only requests Approval logs of indexed Safes; any other address would never get an update.
        if fetch_safe_by_address(db, safe.as_ref())
            .await
            .map_err(|error| errors::graphql_error(errors::query_failed("query Safe", error)))?
            .is_none()
        {
            return Err(errors::graphql_error(errors::not_found("Safe", &address)));
        }

        // Under the coordination lock, so the stream starts at a block boundary and cannot miss a reorg
        // signal. Bounded like the other synchronized reads, so a busy indexer fails the subscription
        // instead of hanging it.
        let (events, shutdown) = indexer_state
            .read_synchronized(SYNCHRONIZED_READ_TIMEOUT, async {
                (
                    indexer_state.subscribe_to_events(),
                    indexer_state.subscribe_to_shutdown(),
                )
            })
            .await
            .map_err(|error| synchronized_read_timed_out("subscribe to HOPR allowance updates", error))?;
        let initial = async move {
            rpc.get_hopr_allowance(safe, channels)
                .await
                .map_err(|error| errors::graphql_error(errors::rpc_query_failed("query HOPR allowance", error)))
        };
        let (owner, spender) = (safe.to_hex(), channels.to_hex());
        Ok(
            safe_allowance_stream(safe, initial, events, shutdown).map(move |allowance| {
                allowance.map(|allowance| SafeHoprApproval {
                    owner: owner.clone(),
                    spender: spender.clone(),
                    allowance: TokenValueString(allowance.to_string()),
                })
            }),
        )
    }

    /// Stream indexed Curvy `PendingNotes` entries with an optional historical phase.
    #[graphql(name = "curvyPendingNote")]
    async fn curvy_pending_note(
        &self,
        ctx: &Context<'_>,
        #[graphql(
            name = "fromBlock",
            desc = "Earliest block number to replay before live streaming starts"
        )]
        from_block: Option<UInt64>,
    ) -> Result<impl Stream<Item = Result<CurvyPendingNote>>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx.data::<IndexerState>()?.clone();
        let snapshots = ctx.data::<SubscriptionSnapshots>()?.clone();
        let (watermark, event_receiver, shutdown_receiver) =
            capture_watermark_synchronized(&indexer_state, &db).await?;
        let start_block = curvy_start_block(from_block)?;
        let mut query =
            curvy_pending_note::Entity::find().filter(curvy_pending_note::Column::PublishedBlock.lte(watermark.block));
        if let Some(start_block) = start_block {
            query = query.filter(curvy_pending_note::Column::PublishedBlock.gte(start_block.database));
        }
        let historical = curvy_history_stream(
            snapshots.limiter.clone(),
            db,
            query
                .order_by_asc(curvy_pending_note::Column::PublishedBlock)
                .order_by_asc(curvy_pending_note::Column::PublishedTxIndex)
                .order_by_asc(curvy_pending_note::Column::PublishedLogIndex)
                .order_by_asc(curvy_pending_note::Column::EventItemIndex),
            CurvyHistoryPosition {
                columns: curvy_pending_note::Entity::POSITION,
                of: |row| {
                    [
                        row.published_block,
                        row.published_tx_index,
                        row.published_log_index,
                        row.event_item_index,
                    ]
                },
            },
            CURVY_HISTORY_PAGE_SIZE,
            "fetch Curvy pending-note history",
            curvy::pending_note,
        );
        Ok(curvy_event_stream(
            historical,
            event_receiver,
            shutdown_receiver,
            start_block.map(|start_block| start_block.api),
            |event| match event {
                IndexerEvent::CurvyPendingNote(event) => Some(event.clone()),
                _ => None,
            },
        ))
    }

    /// Stream indexed Curvy `CommittedNotes` entries with an optional historical phase.
    #[graphql(name = "curvyCommittedNote")]
    async fn curvy_committed_note(
        &self,
        ctx: &Context<'_>,
        #[graphql(
            name = "fromBlock",
            desc = "Earliest block number to replay before live streaming starts"
        )]
        from_block: Option<UInt64>,
    ) -> Result<impl Stream<Item = Result<CurvyCommittedNote>>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx.data::<IndexerState>()?.clone();
        let snapshots = ctx.data::<SubscriptionSnapshots>()?.clone();
        let (watermark, event_receiver, shutdown_receiver) =
            capture_watermark_synchronized(&indexer_state, &db).await?;
        let start_block = curvy_start_block(from_block)?;
        let mut query = curvy_committed_note::Entity::find()
            .filter(curvy_committed_note::Column::PublishedBlock.lte(watermark.block));
        if let Some(start_block) = start_block {
            query = query.filter(curvy_committed_note::Column::PublishedBlock.gte(start_block.database));
        }
        let historical = curvy_history_stream(
            snapshots.limiter.clone(),
            db,
            query
                .order_by_asc(curvy_committed_note::Column::PublishedBlock)
                .order_by_asc(curvy_committed_note::Column::PublishedTxIndex)
                .order_by_asc(curvy_committed_note::Column::PublishedLogIndex)
                .order_by_asc(curvy_committed_note::Column::EventItemIndex),
            CurvyHistoryPosition {
                columns: curvy_committed_note::Entity::POSITION,
                of: |row| {
                    [
                        row.published_block,
                        row.published_tx_index,
                        row.published_log_index,
                        row.event_item_index,
                    ]
                },
            },
            CURVY_HISTORY_PAGE_SIZE,
            "fetch Curvy committed-note history",
            curvy::committed_note,
        );
        Ok(curvy_event_stream(
            historical,
            event_receiver,
            shutdown_receiver,
            start_block.map(|start_block| start_block.api),
            |event| match event {
                IndexerEvent::CurvyCommittedNote(event) => Some(event.clone()),
                _ => None,
            },
        ))
    }

    /// Stream indexed Curvy `CommittedNullifiers` entries with an optional historical phase.
    #[graphql(name = "curvyCommittedNullifier")]
    async fn curvy_committed_nullifier(
        &self,
        ctx: &Context<'_>,
        #[graphql(
            name = "fromBlock",
            desc = "Earliest block number to replay before live streaming starts"
        )]
        from_block: Option<UInt64>,
    ) -> Result<impl Stream<Item = Result<CurvyCommittedNullifier>>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx.data::<IndexerState>()?.clone();
        let snapshots = ctx.data::<SubscriptionSnapshots>()?.clone();
        let (watermark, event_receiver, shutdown_receiver) =
            capture_watermark_synchronized(&indexer_state, &db).await?;
        let start_block = curvy_start_block(from_block)?;
        let mut query = curvy_committed_nullifier::Entity::find()
            .filter(curvy_committed_nullifier::Column::PublishedBlock.lte(watermark.block));
        if let Some(start_block) = start_block {
            query = query.filter(curvy_committed_nullifier::Column::PublishedBlock.gte(start_block.database));
        }
        let historical = curvy_history_stream(
            snapshots.limiter.clone(),
            db,
            query
                .order_by_asc(curvy_committed_nullifier::Column::PublishedBlock)
                .order_by_asc(curvy_committed_nullifier::Column::PublishedTxIndex)
                .order_by_asc(curvy_committed_nullifier::Column::PublishedLogIndex)
                .order_by_asc(curvy_committed_nullifier::Column::EventItemIndex),
            CurvyHistoryPosition {
                columns: curvy_committed_nullifier::Entity::POSITION,
                of: |row| {
                    [
                        row.published_block,
                        row.published_tx_index,
                        row.published_log_index,
                        row.event_item_index,
                    ]
                },
            },
            CURVY_HISTORY_PAGE_SIZE,
            "fetch Curvy committed-nullifier history",
            curvy::committed_nullifier,
        );
        Ok(curvy_event_stream(
            historical,
            event_receiver,
            shutdown_receiver,
            start_block.map(|start_block| start_block.api),
            |event| match event {
                IndexerEvent::CurvyCommittedNullifier(event) => Some(event.clone()),
                _ => None,
            },
        ))
    }

    /// Subscribe to health status updates of the API
    ///
    /// Provides updates whenever the server state changes.
    #[graphql(name = "health")]
    async fn health(&self, ctx: &Context<'_>) -> Result<impl Stream<Item = ReadinessState>> {
        let readiness_checker = ctx
            .data::<ReadinessChecker>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("ReadinessChecker", e.message)))?
            .clone();

        Ok(stream! {
            let mut updates = readiness_checker.subscribe();
            readiness_checker.trigger_update().await;

            let mut last_state = readiness_checker.get().await;
            yield last_state;

            loop {
                match updates.recv().await {
                    Ok(state) if state != last_state => {
                        last_state = state;
                        yield state;
                    }
                    Ok(_) => {}
                    Err(async_broadcast::RecvError::Closed) => return,
                    Err(async_broadcast::RecvError::Overflowed(_)) => {
                        let current = readiness_checker.get().await;
                        if current != last_state {
                            last_state = current;
                            yield current;
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to real-time updates of payment channels
    ///
    /// **Streaming Behavior:**
    /// - Emits all matching channels once on subscription start (Phase 1)
    /// - Subsequently emits updates only when channels actually change (Phase 2)
    /// - Uses IndexerState event bus for real-time notifications
    ///
    /// **Phase 1 Ordering:**
    /// The initial snapshot (Phase 1) emits channels in randomized order to prevent
    /// clients from relying on a specific ordering. Clients that reconnect will
    /// receive entries in a different order each time.
    ///
    /// **Update Triggers:**
    /// A channel is re-emitted when:
    /// - The channel's status changes (e.g., OPEN -> PENDINGTOCLOSE -> CLOSED)
    /// - The channel's balance changes
    /// - The channel's epoch or ticket_index changes
    /// - A new channel opens that matches the filters
    ///
    /// **Filters:**
    /// All filters are optional and can be combined:
    /// - `source_key_id`: Only channels from this source account
    /// - `destination_key_id`: Only channels to this destination account
    /// - `concrete_channel_id`: Only this specific channel (with or without 0x prefix)
    /// - `status`: Only channels with this status (OPEN, CLOSED, PENDINGTOCLOSE)
    ///
    /// **Automatic Shutdown:**
    /// The subscription automatically terminates on blockchain reorganization,
    /// requiring clients to reconnect to re-establish consistent state.
    #[graphql(name = "channelUpdated")]
    async fn channel_updated(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Filter by source node keyid")] source_key_id: Option<i32>,
        #[graphql(desc = "Filter by destination node keyid")] destination_key_id: Option<i32>,
        #[graphql(desc = "Filter by concrete channel ID (hexadecimal format)")] concrete_channel_id: Option<String>,
        #[graphql(desc = "Filter by channel status")] status: Option<blokli_api_types::ChannelStatus>,
    ) -> Result<impl Stream<Item = Channel>> {
        // Get dependencies from context
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        let snapshots = ctx.data::<SubscriptionSnapshots>()?.clone();

        // Capture watermark and subscribe to event bus (synchronized)
        let (watermark, mut event_receiver, mut shutdown_receiver) =
            capture_watermark_synchronized(&indexer_state, &db).await?;

        Ok(stream! {
            // Phase 1: Stream historical snapshot of all matching channels at watermark
            match load_phase1(
                load_snapshot(
                    &snapshots.limiter,
                    query_channels_at_watermark_with_filters(
                        &db,
                        &watermark,
                        source_key_id,
                        destination_key_id,
                        concrete_channel_id.clone(),
                        status,
                    ),
                ),
                &mut shutdown_receiver,
            )
            .await
            {
                Some(Ok(mut historical_channels)) => {
                    historical_channels.shuffle(&mut rand::rng());
                    debug!("Phase 1: Yielding {} historical channels", historical_channels.len());
                    for channel in historical_channels {
                        if phase1_shutdown_requested(&mut shutdown_receiver) {
                            return;
                        }
                        yield channel;
                    }
                }
                Some(Err(e)) => {
                    error!(error = ?e, "failed to query historical channels");
                    return; // Terminate subscription on error
                }
                None => return,
            }

            debug!("Phase 2: Listening for channel update events");

            // Phase 2: Stream real-time updates from event bus
            loop {
                tokio::select! {
                    biased;

                    // Check for shutdown signal first
                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("channelUpdated subscription shutting down due to reorg");
                                return; // Terminate subscription on reorg
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for channelUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), continuing", n);
                            }
                        }
                    }

                    // Receive event from event bus
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::ChannelUpdated(channel_update)) => {
                                // Extract channel from event
                                let channel = &channel_update.channel;

                                // Apply filters to the channel
                                if matches_channel_filters(
                                    channel,
                                    source_key_id,
                                    destination_key_id,
                                    concrete_channel_id.as_deref(),
                                    status,
                                ) {
                                    debug!("Yielding channel update: {}", channel.concrete_channel_id);
                                    metrics::observe_emit_latency(published_at);
                                    yield channel.clone();
                                }
                            }
                            Ok(IndexerEvent::AccountUpdated(_)) => {
                                // Account updates don't affect this subscription
                            }
                            Ok(IndexerEvent::KeyBindingFeeUpdated(_)) => {
                                // Key binding fee updates don't affect this subscription
                            }
                            Ok(IndexerEvent::SafeDeployed(_)) => {
                                // Safe deployment doesn't affect this subscription
                            }
                            Ok(IndexerEvent::TicketParametersUpdated(_)) => {
                                // Ticket parameter updates don't affect this subscription
                            }
                            Ok(IndexerEvent::TicketRedeemed(_)) => {
                                // Ticket redeemed don't affect this subscription
                            }
                            Ok(_) => {
                                // Other indexer events don't affect this subscription
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending channelUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "channelUpdated",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to the opened payment channels graph with real-time updates
    ///
    /// **Streaming Behavior:**
    /// - Emits one OpenedChannelsGraphEntry per non-closed channel
    /// - Each entry contains a single channel with its source and destination accounts
    /// - On subscription start, emits all existing open and pending-to-close channels as separate entries
    /// - Subsequently, emits updates when any channel changes, including non-open states
    ///
    /// **Phase 1 Ordering:**
    /// The initial snapshot (Phase 1) emits channels in randomized order to prevent
    /// clients from relying on a specific ordering. Clients that reconnect will
    /// receive entries in a different order each time.
    ///
    /// **Building the Graph:**
    /// Clients receive entries incrementally (one per channel) and should accumulate
    /// them to build the complete network topology. Entries should be merged by
    /// concrete channel ID. Closed-channel entries are intentional removal signals
    /// for consumers that maintain an open-channel graph.
    ///
    /// **Update Triggers:**
    /// An entry is re-emitted for a channel when:
    /// - The channel's status changes (e.g., OPEN -> PENDINGTOCLOSE)
    /// - The channel's balance changes
    /// - The channel closes (emitted with CLOSED status so consumers can remove it)
    /// - A new channel opens (new entry emitted)
    ///
    /// **Example:**
    /// If the network has three open channels: channelA (A->B), channelB (B->A), channelC (A->C),
    /// the subscription emits three separate OpenedChannelsGraphEntry objects, each containing
    /// one channel with its source and destination accounts.
    ///
    /// **Note:** This is a directed graph. Bidirectional communication requires
    /// channels in both directions, each emitted as a separate entry.
    ///
    /// **Resuming:**
    /// Entries carry a `cursor` (every live update, and the last snapshot entry). A client that reconnects passes
    /// the last cursor it received as `after`. Instead of the snapshot, it then receives the latest state of every
    /// channel that changed after that cursor, closed channels included and oldest change first, followed by live
    /// updates. No change is lost while the client was disconnected.
    ///
    /// A cursor from a block this server has not indexed yet is rejected with the error code
    /// `CURSOR_AHEAD_OF_INDEX`; the client then subscribes without a cursor to start from a snapshot. A failure
    /// while loading the initial state, or a lagging event bus, ends the stream with a terminal error.
    #[graphql(name = "openedChannelGraphUpdated")]
    async fn opened_channel_graph_updated(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Cursor of the last entry received; resumes with every channel change after it")]
        after: Option<ChannelStateCursor>,
    ) -> Result<impl Stream<Item = Result<OpenedChannelsGraphEntry>>> {
        // Get dependencies from context
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        let snapshots = ctx.data::<SubscriptionSnapshots>()?.clone();

        let after = after.map(cursor_to_watermark).transpose()?;

        // Capture watermark and subscribe to event bus (synchronized)
        let (watermark, point, mut event_receiver, mut shutdown_receiver) =
            capture_snapshot_point_synchronized(&indexer_state, &db).await?;

        // A cursor from a block this server has not indexed cannot be resumed from: the client must start over
        if let Some(after) = &after {
            ensure_cursor_not_ahead(after, &watermark)?;
        }

        Ok(stream! {
            match after {
                // Phase 1, resumed: every channel that changed after the client's cursor, closed ones included
                Some(after) => match load_phase1(
                    load_snapshot(
                        &snapshots.limiter,
                        query_channel_changes_after(&db, &after, &watermark),
                    ),
                    &mut shutdown_receiver,
                )
                .await
                {
                    Some(Ok(changed_channels)) => {
                        for channel_update in changed_channels {
                            if phase1_shutdown_requested(&mut shutdown_receiver) {
                                return;
                            }
                            let cursor = channel_update.position;
                            yield Ok(channel_update_to_graph_entry(channel_update, cursor));
                        }
                    }
                    Some(Err(e)) => {
                        error!(error = ?e, "failed to query channel changes to resume from");
                        yield Err(e);
                        return; // Terminate subscription on error
                    }
                    None => return,
                },
                // Phase 1: Stream historical snapshot of all non-closed channels at watermark.
                // Every subscription that starts at the same point gets the same rows, so they are
                // loaded once and shared.
                None => match load_phase1(
                    snapshots.channel_graph.get_or_load(point, {
                        let (db, limiter) = (db.clone(), snapshots.limiter.clone());
                        async move { load_snapshot(&limiter, query_channels_at_watermark(&db, &watermark)).await }
                    }),
                    &mut shutdown_receiver,
                )
                .await
                {
                    Some(Ok(historical_channels)) => {
                        // Only the last entry carries a cursor: a client cut off earlier has not seen the whole
                        // snapshot, so it must start over rather than resume.
                        let last = historical_channels.len().saturating_sub(1);
                        for (index, row) in shuffled_order(historical_channels.len()).into_iter().enumerate() {
                            if phase1_shutdown_requested(&mut shutdown_receiver) {
                                return;
                            }
                            let cursor = (index == last).then(|| watermark_position(&watermark)).flatten();
                            yield Ok(channel_update_to_graph_entry(historical_channels[row].clone(), cursor));
                        }
                    }
                    Some(Err(e)) => {
                        error!(error = ?e, "failed to query historical channels");
                        yield Err(e);
                        return; // Terminate subscription on error
                    }
                    None => return,
                },
            }

            // Phase 2: Stream real-time updates from event bus
            loop {
                tokio::select! {
                    biased;

                    // Check for shutdown signal first
                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("Subscription shutting down due to reorg");
                                return; // Terminate subscription on reorg
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed, missed {} signals", n);
                                // Continue - overflow on shutdown signal is not critical
                            }
                        }
                    }

                    // Receive event from event bus
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::ChannelUpdated(channel_update)) => {
                                // Convert from ChannelUpdate (internal) to OpenedChannelsGraphEntry (API)
                                let cursor = channel_update.position;
                                metrics::observe_emit_latency(published_at);
                                yield Ok(channel_update_to_graph_entry(ChannelUpdate::clone(channel_update), cursor));
                            }
                            Ok(IndexerEvent::AccountUpdated(_)) => {
                                // Account updates don't affect this subscription
                                // Just continue to next event
                            }
                            Ok(IndexerEvent::KeyBindingFeeUpdated(_)) => {
                                // Key binding fee updates don't affect this subscription
                                // Just continue to next event
                            }
                            Ok(IndexerEvent::SafeDeployed(_)) => {
                                // Safe deployment doesn't affect this subscription
                            }
                            Ok(IndexerEvent::TicketParametersUpdated(_)) => {
                                // Ticket parameter updates don't affect this subscription
                            }
                            Ok(IndexerEvent::TicketRedeemed(_)) => {
                                // Ticket redeemed don't affect this subscription
                            }
                            Ok(_) => {
                                // Other indexer events don't affect this subscription
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "openedChannelGraphUpdated",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                yield Err(errors::graphql_subscription_lagged_error("openedChannelGraphUpdated", n));
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to real-time updates of account information
    ///
    /// Provides updates whenever there is a change in account information, including
    /// balance changes, Safe address linking, and multiaddress announcements.
    /// Optional filters can be applied to only receive updates for specific accounts.
    ///
    /// Uses the IndexerState event bus for real-time notifications:
    /// - Emits matching accounts on subscription start (Phase 1)
    /// - Streams updates when `IndexerEvent::AccountUpdated` events are received (Phase 2)
    /// - Automatically shuts down on blockchain reorganization
    ///
    /// **Phase 1 Ordering:**
    /// The initial snapshot (Phase 1) emits accounts in randomized order to prevent
    /// clients from relying on a specific ordering. Clients that reconnect will
    /// receive entries in a different order each time.
    #[graphql(name = "accountUpdated")]
    async fn account_updated(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Filter by account keyid")] keyid: Option<i64>,
        #[graphql(desc = "Filter by packet key (peer ID format)")] packet_key: Option<String>,
        #[graphql(desc = "Filter by chain key (hexadecimal format)")] chain_key: Option<String>,
    ) -> Result<impl Stream<Item = Account>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();
        let snapshots = ctx.data::<SubscriptionSnapshots>()?.clone();

        Ok(stream! {
            // Subscribe to events and shutdown first to avoid missing events
            let mut event_receiver = indexer_state.subscribe_to_events();
            let mut shutdown_receiver = indexer_state.subscribe_to_shutdown();

            // Emit initial matching accounts
            let is_unfiltered = keyid.is_none() && packet_key.is_none() && chain_key.is_none();
            let initial_accounts = load_phase1(
                async {
                    if is_unfiltered {
                        Self::load_all_accounts_shared(&snapshots, &indexer_state, &db).await
                    } else {
                        load_snapshot(
                            &snapshots.limiter,
                            Self::fetch_filtered_accounts(&db, keyid, packet_key.clone(), chain_key.clone()),
                        )
                        .await
                        .map(Arc::new)
                    }
                },
                &mut shutdown_receiver,
            )
            .await;
            match initial_accounts {
                Some(Ok(accounts)) => {
                    for row in shuffled_order(accounts.len()) {
                        if phase1_shutdown_requested(&mut shutdown_receiver) {
                            return;
                        }
                        yield accounts[row].clone();
                    }
                }
                Some(Err(e)) => {
                    error!(error = ?e, "failed to fetch initial accounts");
                    return; // Terminate subscription on error
                }
                None => return,
            }

            // Stream updates from event bus
            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("accountUpdated subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for accountUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), continuing", n);
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::AccountUpdated(account)) => {
                                // Apply filters
                                if matches_account_filters(account, keyid, packet_key.as_deref(), chain_key.as_deref()) {
                                    metrics::observe_emit_latency(published_at);
                                    yield account.clone();
                                }
                            }
                            Ok(_) => {
                                // Other events (ChannelUpdated, etc.) - ignore
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending accountUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "accountUpdated",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to real-time changes of service registry entries
    ///
    /// Emits on registration, update and deregistration. Optional filters restrict the stream to
    /// a single service type, a single node, or both.
    ///
    /// Uses the IndexerState event bus for real-time notifications:
    /// - Streams changes when `IndexerEvent::ServiceEntryUpdated` events are received
    /// - Automatically shuts down on blockchain reorganization
    ///
    /// Before live changes, every subscription emits each matching entry present at its captured
    /// watermark as `REGISTERED`. The snapshot is page-walked, so an unfiltered subscription does
    /// not require one unbounded database response.
    #[graphql(name = "serviceUpdated")]
    async fn service_updated(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Filter by service type - ASCII name such as gvpn:exit, or 0x-prefixed hex")]
        service_type: Option<String>,
        #[graphql(desc = "Filter by node chain address (hexadecimal format)")] node: Option<String>,
    ) -> Result<impl Stream<Item = ServiceUpdate>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        // Both filters are normalized once, so that the comparison against every event is a plain
        // string equality and a hex filter matches an entry the schema renders by its ASCII name.
        let parsed_service_type = service_type.as_deref().map(parse_service_type).transpose()?;
        let service_type_filter = parsed_service_type.as_ref().map(ToString::to_string);
        let node_filter = normalize_node_filter(node.as_deref())?;
        let node_address = node_filter
            .as_deref()
            .map(Address::from_hex)
            .transpose()
            .map_err(|e| async_graphql::Error::new(format!("invalid node filter: {e}")))?;

        // Subscribe under the coordination lock rather than mid-block, so that the stream starts
        // at a block boundary and cannot observe half of a block's events.
        let (watermark, mut event_receiver, mut shutdown_receiver) =
            capture_watermark_synchronized(&indexer_state, &db).await?;
        let snapshots = ctx.data::<SubscriptionSnapshots>()?;
        let initial = match load_phase1(
            load_snapshot(
                &snapshots.limiter,
                query_service_entries_at_watermark(
                    &db,
                    &watermark,
                    parsed_service_type.as_ref().map(AsRef::as_ref),
                    node_address.as_ref().map(AsRef::as_ref),
                ),
            ),
            &mut shutdown_receiver,
        )
        .await
        {
            Some(initial) => Some(initial?),
            None => None,
        };

        Ok(stream! {
            match initial {
                Some(initial) => {
                    for update in initial {
                        if phase1_shutdown_requested(&mut shutdown_receiver) {
                            return;
                        }
                        yield update;
                    }
                }
                None => return,
            }
            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("serviceUpdated subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for serviceUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), terminating serviceUpdated for resync", n);
                                return;
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::ServiceEntryUpdated(update)) => {
                                if matches_service_filters(update, service_type_filter.as_deref(), node_filter.as_deref()) {
                                    metrics::observe_emit_latency(published_at);
                                    yield update.clone();
                                }
                            }
                            Ok(_) => {
                                // Other events (AccountUpdated, ChannelUpdated, etc.) - ignore
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending serviceUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!("Event bus overflowed ({}); terminating serviceUpdated for resync", n);
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to real-time changes of service type and registry-wide configuration
    ///
    /// Uses the IndexerState event bus for real-time notifications:
    /// - Streams changes when `IndexerEvent::ServiceTypeUpdated` events are received
    /// - Automatically shuts down on blockchain reorganization
    ///
    /// Emits current complete type configurations before switching to live changes. Use
    /// `serviceRegistryConfigUpdated` for the separate registry-wide configuration.
    ///
    /// The two registry-wide kinds carry no service type, so a `serviceType` filter excludes them.
    #[graphql(name = "serviceTypeUpdated")]
    async fn service_type_updated(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Filter by service type - ASCII name such as gvpn:exit, or 0x-prefixed hex")]
        service_type: Option<String>,
    ) -> Result<impl Stream<Item = ServiceTypeUpdate>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        let parsed_service_type = service_type.as_deref().map(parse_service_type).transpose()?;
        let service_type_filter = parsed_service_type.as_ref().map(ToString::to_string);

        let (initial, mut event_receiver, mut shutdown_receiver) =
            capture_service_types_synchronized(&indexer_state, &db, parsed_service_type.as_ref()).await?;

        Ok(stream! {
            for update in initial {
                yield update;
            }
            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("serviceTypeUpdated subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for serviceTypeUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), terminating serviceTypeUpdated for resync", n);
                                return;
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::ServiceTypeUpdated(update)) => {
                                if matches_service_type_filter(update, service_type_filter.as_deref()) {
                                    metrics::observe_emit_latency(published_at);
                                    yield update.clone();
                                }
                            }
                            Ok(_) => {
                                // Other events (AccountUpdated, ChannelUpdated, etc.) - ignore
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending serviceTypeUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!("Event bus overflowed ({}); terminating serviceTypeUpdated for resync", n);
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to the complete registry-wide configuration.
    ///
    /// The first item is an atomic snapshot of the current type registration fee and node-safe
    /// registry pointer. Later items contain the complete configuration after either value changes.
    #[graphql(name = "serviceRegistryConfigUpdated")]
    async fn service_registry_config_updated(
        &self,
        ctx: &Context<'_>,
    ) -> Result<impl Stream<Item = ServiceRegistryConfig>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        let (initial, mut event_receiver, mut shutdown_receiver) =
            capture_service_registry_config_synchronized(&indexer_state, &db).await?;

        Ok(stream! {
            yield initial;

            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("serviceRegistryConfigUpdated subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for serviceRegistryConfigUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), terminating serviceRegistryConfigUpdated for resync", n);
                                return;
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::ServiceTypeUpdated(update)) => {
                                if let Some(config) = &update.registry_config {
                                    metrics::observe_emit_latency(published_at);
                                    yield config.clone();
                                }
                            }
                            Ok(_) => {}
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending serviceRegistryConfigUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!("Event bus overflowed ({}); terminating serviceRegistryConfigUpdated for resync", n);
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to real-time updates of ticket price and winning probability
    ///
    /// Provides updates whenever there is a change in the ticket price or minimum
    /// winning probability on-chain. These values are essential for ticket validation
    /// and payment channel operation.
    ///
    /// Uses the IndexerState event bus for real-time notifications:
    /// - Emits current value on subscription start
    /// - Streams updates when TicketParametersUpdated events are received
    /// - Automatically shuts down on blockchain reorganization
    #[graphql(name = "ticketParametersUpdated")]
    async fn ticket_parameters_updated(&self, ctx: &Context<'_>) -> Result<impl Stream<Item = TicketParameters>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        Ok(stream! {
            // Create subscription channels early to avoid missing events between initial fetch and loop
            let mut event_receiver = indexer_state.subscribe_to_events();
            let mut shutdown_receiver = indexer_state.subscribe_to_shutdown();

            // Track last emitted value to avoid duplicate emissions
            let mut last_params: Option<TicketParameters> = None;

            // Emit current value from DB (if available)
            match Self::fetch_ticket_parameters(&db).await {
                Ok(Some(params)) => {
                    last_params = Some(params.clone());
                    yield params;
                }
                Ok(None) => {
                    warn!("Ticket parameters not initialized when subscribing to ticketParametersUpdated");
                }
                Err(e) => {
                    error!(error = ?e, "failed to fetch ticket parameters");
                }
            }

            // Stream real-time updates from event bus
            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("ticketParametersUpdated subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for ticketParametersUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), continuing", n);
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::TicketParametersUpdated(params)) => {
                                // Only emit if value changed
                                if last_params.as_ref() != Some(params) {
                                    last_params = Some(params.clone());
                                    metrics::observe_emit_latency(published_at);
                                    yield params.clone();
                                }
                            }
                            Ok(IndexerEvent::AccountUpdated(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::ChannelUpdated(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::KeyBindingFeeUpdated(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::SafeDeployed(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::TicketRedeemed(_)) => {
                                // Ticket redeemed don't affect this subscription
                            }
                            Ok(_) => {
                                // Other indexer events don't affect this subscription
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending ticketParametersUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "ticketParametersUpdated",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Streams updates to the key binding fee.
    ///
    /// Emits the current fee once when the subscription starts, then emits new fee
    /// values whenever a `KeyBindingFeeUpdated` event is processed while the indexer
    /// is synced. Consecutive duplicate fee values are suppressed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures::StreamExt;
    ///
    /// // In an async context with a GraphQL `Context` available:
    /// // let stream = root.key_binding_fee_updated(&ctx).await.unwrap();
    /// // let mut stream = Box::pin(stream);
    /// // if let Some(fee) = stream.next().await {
    /// //     println!("current fee: {}", fee.0);
    /// // }
    /// ```
    #[graphql(name = "keyBindingFeeUpdated")]
    async fn key_binding_fee_updated(&self, ctx: &Context<'_>) -> Result<impl Stream<Item = TokenValueString>> {
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        Ok(stream! {
            // Create subscription channels early to avoid missing events between initial fetch and loop
            let mut event_receiver = indexer_state.subscribe_to_events();
            let mut shutdown_receiver = indexer_state.subscribe_to_shutdown();

            // Track last value to avoid duplicate emissions
            let mut last_fee: Option<TokenValueString> = None;

            // Emit current value from DB (if available)
            match chain_info::Entity::find().one(&db).await {
                Ok(Some(info)) => {
                    if let Some(bytes) = info.key_binding_fee.as_ref() {
                        let fee_str = PrimitiveHoprBalance::from_be_bytes(bytes).to_string();
                        let current = TokenValueString(fee_str);
                        last_fee = Some(current.clone());
                        yield current;
                    }
                }
                Ok(None) => {
                    warn!("chain_info not initialized when subscribing to keyBindingFeeUpdated");
                }
                Err(e) => {
                    error!(error = ?e, "failed to fetch chain_info for keyBindingFeeUpdated");
                }
            }

            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("keyBindingFeeUpdated subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for keyBindingFeeUpdated");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), continuing", n);
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::KeyBindingFeeUpdated(fee)) => {
                                if last_fee.as_ref() != Some(fee) {
                                    last_fee = Some(fee.clone());
                                    metrics::observe_emit_latency(published_at);
                                    yield fee.clone();
                                }
                            }
                            Ok(IndexerEvent::AccountUpdated(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::ChannelUpdated(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::SafeDeployed(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::TicketParametersUpdated(_)) => {
                                // Irrelevant for this subscription
                            }
                            Ok(IndexerEvent::TicketRedeemed(_)) => {
                                // Ticket redeemed don't affect this subscription
                            }
                            Ok(_) => {
                                // Other indexer events don't affect this subscription
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending keyBindingFeeUpdated subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "keyBindingFeeUpdated",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Streams newly deployed safes as `Safe` objects.
    ///
    /// The stream yields a `Safe` for each `SafeDeployed` event observed by the indexer.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// # use futures::StreamExt;
    /// // `root` is a `SubscriptionRoot` and `ctx` is an `async_graphql::Context<'_>`
    /// let mut stream = root.safe_deployed(&ctx).await.unwrap();
    /// while let Some(safe) = stream.next().await {
    ///     println!("{}", safe.address);
    /// }
    /// ```
    #[graphql(name = "safeDeployed")]
    async fn safe_deployed(&self, ctx: &Context<'_>) -> Result<impl Stream<Item = Safe>> {
        debug!("safeDeployed subscription");
        let db = ctx.data::<DatabaseConnection>()?.clone();
        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        // Capture watermark and subscribe to event bus (synchronized)
        let (_watermark, mut event_receiver, mut shutdown_receiver) =
            capture_watermark_synchronized(&indexer_state, &db).await?;

        debug!("subscribed to event bus for safeDeployed");

        Ok(stream! {
            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("Subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed, missed {} signals", n);
                                // Continue - overflow on shutdown signal is not critical
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        debug!(?event_result, "received an event in safe_deployed subscription");
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::SafeDeployed(safe_addr)) => {
                                let safe_addr_bytes = safe_addr.as_ref().to_vec();
                                debug!(?safe_addr_bytes, "safe address");
                                let current = match fetch_safe_by_address(&db, &safe_addr_bytes).await {
                                    Ok(Some(current)) => current,
                                    Ok(None) => {
                                        error!("Safe deployed event received but safe not found in DB: {}", safe_addr);
                                        continue;
                                    }
                                    Err(e) => {
                                        error!("Failed to query safe for deployed event: {}", e);
                                        continue;
                                    }
                                };

                                let current_safe_address = current.address.clone();
                                let threshold = match fetch_safe_threshold_by_address(&db, &current_safe_address).await {
                                    Ok(threshold) => threshold,
                                    Err(e) => {
                                        warn!(
                                            safe_address = ?current_safe_address,
                                            error = %e,
                                            "Failed to fetch threshold for safe, returning null"
                                        );
                                        None
                                    }
                                };

                                let current = CurrentSafe {
                                    threshold,
                                    address: current.address,
                                    module_address: current.module_address,
                                    chain_key: current.chain_key,
                                };

                                debug!(safe_address = ?current.address, "processing SafeDeployed event");
                                let registered_nodes = match hopr_node_safe_registration::Entity::find()
                                    .filter(hopr_node_safe_registration::Column::SafeAddress.eq(current.address.clone()))
                                    .all(&db)
                                    .await
                                {
                                    Ok(registrations) => registrations
                                        .into_iter()
                                        .filter_map(|reg| Address::try_from(reg.node_address.as_slice()).ok())
                                        .map(|addr| addr.to_hex())
                                        .collect(),
                                    Err(e) => {
                                        warn!(
                                            safe_address = ?current.address,
                                            error = %e,
                                            "Failed to fetch registered nodes for safe, returning empty list"
                                        );
                                        Vec::new()
                                    }
                                };
                                debug!(?current, "yielding Safe from SafeDeployed event");
                                let owners = match owners_for_safe(&db, current.address.clone()).await {
                                    Ok(owners) => owners,
                                    Err(e) => {
                                        warn!(
                                            safe_address = ?current.address,
                                            code = %e.code,
                                            message = %e.message,
                                            "Failed to fetch safe owners, skipping subscription payload"
                                        );
                                        continue;
                                    }
                                };

                                metrics::observe_emit_latency(published_at);
                                yield Safe {
                                    address: Address::new(&current.address).to_hex(),
                                    module_address: Address::new(&current.module_address).to_hex(),
                                    chain_key: Address::new(&current.chain_key).to_hex(),
                                    threshold: current.threshold,
                                    owners,
                                    registered_nodes,
                                };
                            }
                            Ok(_) => {}
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "safeDeployed",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Subscribe to real-time updates of a specific transaction
    ///
    /// Provides updates whenever the status of the specified transaction changes,
    /// including validation, submission, confirmation, revert, and failure events.
    ///
    /// Uses event-driven delivery for immediate updates plus periodic store reconciliation
    /// to recover from dropped notifications. Follows a 2-phase approach:
    /// - Phase 1: Emit current transaction state if it exists
    /// - Phase 2: Listen for status update events and reconcile with current state
    #[graphql(name = "transactionUpdated")]
    async fn transaction_updated(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Transaction ID to monitor (UUID)")] id: ID,
    ) -> Result<impl Stream<Item = Transaction>> {
        let transaction_id = Uuid::parse_str(id.as_str()).map_err(|e| {
            async_graphql::Error::new(format!("Invalid transaction ID format: {}. Expected UUID format.", e))
        })?;

        let transaction_store = ctx.data::<Arc<TransactionStore>>()?.clone();

        // Subscribe to transaction events before checking current state
        // to avoid race condition where we miss an update
        let mut event_receiver = transaction_store.subscribe();
        let initial_record = transaction_store
            .get_public(transaction_id)
            .map_err(|_| errors::transaction_not_found(transaction_id))?;

        Ok(stream! {
            let is_terminal_status = |s: &StoreTransactionStatus| {
                matches!(
                    s,
                    StoreTransactionStatus::Confirmed
                        | StoreTransactionStatus::Reverted
                        | StoreTransactionStatus::Timeout
                        | StoreTransactionStatus::ValidationFailed
                        | StoreTransactionStatus::SubmissionFailed
                )
            };

            // Phase 1: Emit the state captured after subscribing to the event bus.
            let mut last_record = initial_record;
            let is_terminal = is_terminal_status(&last_record.status);

            yield transaction_from_record(last_record.clone());

            if is_terminal {
                return;
            }

            // Phase 2: Listen for events and periodically reconcile with the store. The
            // reconciliation makes a dropped notification recoverable.
            let mut reconciliation = interval(Duration::from_secs(5));
            reconciliation.set_missed_tick_behavior(MissedTickBehavior::Skip);
            reconciliation.tick().await;

            loop {
                let should_reconcile = tokio::select! {
                    event = event_receiver.recv() => {
                        match event {
                            Ok(TransactionEvent::StatusUpdated { id, .. }) => id == transaction_id,
                            Err(async_broadcast::RecvError::Closed) => break,
                            Err(async_broadcast::RecvError::Overflowed(missed)) => {
                                metrics::add_events_lost(missed);
                                warn!(
                                    %transaction_id,
                                    missed,
                                    "Transaction subscription missed events; reconciling from the store"
                                );
                                true
                            }
                        }
                    }
                    _ = reconciliation.tick() => true,
                };

                // Unrelated global-bus events cannot change this transaction. Avoid a
                // store read for each one; periodic reconciliation still recovers a
                // dropped notification.
                if !should_reconcile {
                    continue;
                }

                let record = match transaction_store.get_public(transaction_id) {
                    Ok(record) => record,
                    Err(_) => break,
                };
                if record == last_record {
                    continue;
                }

                last_record = record.clone();
                let is_terminal = is_terminal_status(&last_record.status);

                yield transaction_from_record(record);

                if is_terminal {
                    break;
                }
            }
        })
    }

    /// Subscribe to real-time updates of ticket redemptions.
    ///
    /// Streams a [`RedeemTicketDetails`] item each time a ticket redemption event
    /// is observed on-chain. Covers both successful redemptions and inner Safe
    /// transaction rejections (see [`RedemptionResult`]).
    ///
    /// At most one of the three filter arguments is typically supplied. When none
    /// are given, all ticket redemption events are emitted. Input addresses and
    /// channel IDs are validated as hex before the stream is established.
    #[graphql(name = "ticketRedeemed")]
    async fn ticket_redeemed(
        &self,
        ctx: &Context<'_>,
        #[graphql(desc = "Filter by channel ID (hexadecimal format)")] channel_id: Option<ID>,
        #[graphql(desc = "Filter by ticket issuer (hexadecimal format)")] issuer_address: Option<ID>,
        #[graphql(desc = "Filter by ticket recipient (hexadecimal format)")] recipient_address: Option<ID>,
    ) -> Result<impl Stream<Item = RedeemTicketDetails>> {
        // Validate correctness of input parameters
        if let Some(channel_id) = &channel_id {
            let stripped = channel_id.strip_prefix("0x").unwrap_or(channel_id.as_str());
            if stripped.len() != 64 {
                return Err(async_graphql::Error::new(
                    "Invalid channel ID format: must be a 32-byte hex value (64 hex chars, optional 0x prefix)",
                ));
            }
            hex::decode(stripped).map_err(|e| {
                async_graphql::Error::new(format!("Invalid channel ID format: {}. Expected hex format.", e))
            })?;
        }
        if let Some(issuer_address) = &issuer_address {
            Address::from_hex(issuer_address.as_str()).map_err(|e| {
                async_graphql::Error::new(format!("Invalid issuer address format: {}. Expected hex format.", e))
            })?;
        }
        if let Some(recipient_address) = &recipient_address {
            Address::from_hex(recipient_address.as_str()).map_err(|e| {
                async_graphql::Error::new(format!("Invalid recipient address format: {}. Expected hex format.", e))
            })?;
        }

        let indexer_state = ctx
            .data::<IndexerState>()
            .map_err(|e| async_graphql::Error::new(errors::messages::context_error("IndexerState", e.message)))?
            .clone();

        Ok(stream! {
            // Subscribe to events and shutdown first to avoid missing events
            let mut event_receiver = indexer_state.subscribe_to_events();
            let mut shutdown_receiver = indexer_state.subscribe_to_shutdown();

            // Stream updates from event bus
            loop {
                tokio::select! {
                    biased;

                    shutdown_result = shutdown_receiver.recv() => {
                        match shutdown_result {
                            Ok(_) => {
                                info!("ticketRedeemed subscription shutting down due to reorg");
                                return;
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                warn!("Shutdown channel closed for ticketRedeemed");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                warn!("Shutdown signal overflowed ({}), continuing", n);
                            }
                        }
                    }
                    event_result = event_receiver.recv() => {
                        let published_at = event_result.as_ref().ok().map(|published| published.published_at);
                        match event_result.as_deref().map(PublishedEvent::event) {
                            Ok(IndexerEvent::TicketRedeemed(ticket_redeemed)) => {
                                if match_ticket_filters(ticket_redeemed, &channel_id, &issuer_address, &recipient_address) {
                                metrics::observe_emit_latency(published_at);
                                yield ticket_redeemed.clone().into();
                                }
                            }
                            Ok(_) => {
                                // Other events (ChannelUpdated, etc.) - ignore
                            }
                            Err(async_broadcast::RecvError::Closed) => {
                                info!("Event bus closed, ending ticketRedeemed subscription");
                                return;
                            }
                            Err(async_broadcast::RecvError::Overflowed(n)) => {
                                metrics::add_events_lost(*n);
                                warn!(
                                    subscription = "ticketRedeemed",
                                    missed = n,
                                    "event bus overflowed, ending subscription so the client reconnects"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
    }
}

/// Convert ChannelUpdate (from events) to OpenedChannelsGraphEntry (for GraphQL)
fn channel_update_to_graph_entry(
    update: ChannelUpdate,
    cursor: Option<ChannelStatePosition>,
) -> OpenedChannelsGraphEntry {
    OpenedChannelsGraphEntry {
        channel: update.channel,
        source: update.source,
        destination: update.destination,
        cursor,
    }
}

// Helper methods for fetching data
impl SubscriptionRoot {
    async fn fetch_ticket_parameters(db: &DatabaseConnection) -> Result<Option<TicketParameters>, sea_orm::DbErr> {
        let chain_info = chain_info::Entity::find().one(db).await?;

        Ok(chain_info.map(|info| {
            let ticket_price = if let Some(price_bytes) = info.ticket_price {
                PrimitiveHoprBalance::from_be_bytes(&price_bytes).to_string()
            } else {
                "0 wxHOPR".to_string()
            };

            TicketParameters {
                min_ticket_winning_probability: info.min_incoming_ticket_win_prob,
                ticket_price: TokenValueString(ticket_price),
            }
        }))
    }

    /// Loads every account, sharing the load with the other subscriptions that start at the same
    /// point of the indexed chain
    ///
    /// The caller must already be subscribed to the event bus. The point is captured afterwards,
    /// so every change published after it reaches the caller as an event, while the shared rows
    /// hold at least the state at that point.
    async fn load_all_accounts_shared(
        snapshots: &SubscriptionSnapshots,
        indexer_state: &IndexerState,
        db: &DatabaseConnection,
    ) -> Result<Arc<Vec<Account>>> {
        let (_, point, ..) = capture_snapshot_point_synchronized(indexer_state, db).await?;

        snapshots
            .accounts
            .get_or_load(point, {
                let (db, limiter) = (db.clone(), snapshots.limiter.clone());
                async move { load_snapshot(&limiter, Self::fetch_filtered_accounts(&db, None, None, None)).await }
            })
            .await
    }

    async fn fetch_filtered_accounts(
        db: &DatabaseConnection,
        keyid: Option<i64>,
        packet_key: Option<String>,
        chain_key: Option<String>,
    ) -> Result<Vec<Account>> {
        // Use optimized batch loading from account_aggregation
        let aggregated_accounts = fetch_accounts_with_filters(db, keyid, packet_key, chain_key)
            .await
            .map_err(|e| async_graphql::Error::new(errors::messages::query_error("accounts fetch", e)))?;

        // Convert to GraphQL Account type
        let result = aggregated_accounts
            .into_iter()
            .map(|agg| Account {
                keyid: agg.keyid,
                chain_key: agg.chain_key,
                packet_key: agg.packet_key,
                safe_address: agg.safe_address,
                multi_addresses: agg.multi_addresses,
            })
            .collect();

        Ok(result)
    }
}

/// Normalizes an optional node chain address filter into lowercase `0x` hex.
///
/// Normalizing once at subscription start makes every later comparison a plain string equality,
/// and rejects a malformed address before the stream is handed to the client rather than silently
/// matching nothing.
fn normalize_node_filter(node: Option<&str>) -> Result<Option<String>> {
    node.map(|value| {
        validate_eth_address(value)?;
        Address::from_hex(value)
            .map(|address| address.to_hex())
            .map_err(|e| async_graphql::Error::new(errors::messages::invalid_address(value, e)))
    })
    .transpose()
}

/// Check whether a registry entry change matches the subscription filters.
///
/// Filters are ANDed and both are compared against the already normalized form the payload
/// carries, so an absent filter matches everything.
fn matches_service_filters(update: &ServiceUpdate, service_type: Option<&str>, node: Option<&str>) -> bool {
    service_type.is_none_or(|filter| update.service_type == filter) && node.is_none_or(|filter| update.node == filter)
}

/// Check whether a service type or registry-wide change matches the subscription filter.
///
/// The two registry-wide kinds carry no service type, so a filter excludes them: a client asking
/// for one type is not asking for registry-wide configuration.
fn matches_service_type_filter(update: &ServiceTypeUpdate, service_type: Option<&str>) -> bool {
    match service_type {
        None => true,
        Some(filter) => update.service_type.as_deref() == Some(filter),
    }
}

/// Check whether a ticket redemption event matches the subscription filters.
///
/// Filters are ANDed — all non-`None` arguments must match. An absent filter
/// matches everything.
///
/// * Channel ID comparison strips the `0x` prefix from the filter value if present, then compares against the lowercase
///   hex stored in [`RedeemTicketDetailsInfo::channel_id`].
/// * Address comparisons normalise both the filter value and the stored address via [`Address::from_hex`], giving
///   case-insensitive, prefix-agnostic matching.
///
/// Returns `false` and silently drops the event if either address is unparseable
/// (this is a defensive fallback — inputs are validated before the stream starts).
fn match_ticket_filters(
    info: &RedeemTicketDetailsInfo,
    channel_id: &Option<ID>,
    issuer_address: &Option<ID>,
    recipient_address: &Option<ID>,
) -> bool {
    if let Some(channel_id) = channel_id {
        let channel_id_normalized = channel_id
            .strip_prefix("0x")
            .unwrap_or(channel_id.as_str())
            .to_lowercase();
        if info.channel_id != channel_id_normalized {
            return false;
        }
    }

    if let Some(iss_addr) = issuer_address {
        let iss = match Address::from_hex(iss_addr) {
            Ok(iss) => iss,
            Err(_) => {
                // Invalid address - this should never happen due to early validation of inputs
                return false;
            }
        };
        let iss_info = match Address::from_hex(&info.issuer_address) {
            Ok(iss) => iss,
            Err(_) => {
                // Invalid address
                return false;
            }
        };
        if iss != iss_info {
            return false;
        }
    }

    if let Some(rec_addr) = recipient_address {
        let rec = match Address::from_hex(rec_addr) {
            Ok(rec) => rec,
            Err(_) => {
                // Invalid address - this should never happen due to early validation of inputs
                return false;
            }
        };
        let rec_info = match Address::from_hex(&info.recipient_address) {
            Ok(rec) => rec,
            Err(_) => {
                // Invalid address
                return false;
            }
        };
        if rec != rec_info {
            return false;
        }
    }
    true
}

/// Helper to check if an account matches the subscription filters
///
/// This is used to filter events from the broadcast channel to only emit
/// accounts that match the subscription's filter criteria.
fn matches_account_filters(
    account: &Account,
    keyid: Option<i64>,
    packet_key: Option<&str>,
    chain_key: Option<&str>,
) -> bool {
    if let Some(k) = keyid
        && account.keyid != k
    {
        return false;
    }
    if let Some(pk) = packet_key {
        // Strip 0x prefix if present
        let pk_normalized = pk.strip_prefix("0x").unwrap_or(pk);
        if account.packet_key != pk_normalized {
            return false;
        }
    }
    if let Some(ck) = chain_key {
        // Normalize to canonical hex format
        match Address::from_hex(ck) {
            Ok(addr) => {
                if account.chain_key != addr.to_hex() {
                    return false;
                }
            }
            Err(_) => {
                // Invalid address format cannot match
                return false;
            }
        }
    }
    true
}

/// Helper to check if a channel matches the subscription filters
///
/// This is used to filter events from the broadcast channel to only emit
/// channels that match the subscription's filter criteria.
///
/// # Arguments
///
/// * `channel` - The channel to check
/// * `source_key_id` - Optional filter by source account keyid
/// * `destination_key_id` - Optional filter by destination account keyid
/// * `concrete_channel_id` - Optional filter by concrete channel ID (with or without 0x prefix)
/// * `status` - Optional filter by channel status
///
/// # Returns
///
/// `true` if the channel matches all provided filters, `false` otherwise
fn matches_channel_filters(
    channel: &Channel,
    source_key_id: Option<i32>,
    destination_key_id: Option<i32>,
    concrete_channel_id: Option<&str>,
    status: Option<blokli_api_types::ChannelStatus>,
) -> bool {
    if let Some(src) = source_key_id
        && channel.source != src as i64
    {
        return false;
    }
    if let Some(dst) = destination_key_id
        && channel.destination != dst as i64
    {
        return false;
    }
    if let Some(ch_id) = concrete_channel_id {
        // Normalize both sides by stripping 0x prefix
        let ch_id_normalized = ch_id.strip_prefix("0x").unwrap_or(ch_id);
        let channel_id_normalized = channel
            .concrete_channel_id
            .strip_prefix("0x")
            .unwrap_or(&channel.concrete_channel_id);
        if channel_id_normalized != ch_id_normalized {
            return false;
        }
    }
    if let Some(status_filter) = status
        && channel.status != status_filter
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_broadcast::broadcast;
    use async_graphql::{EmptyMutation, Object, Schema};
    use blokli_api_types::{CurvyCommittedNote, CurvyEventPosition, Hex32, QueryFailedError, RedemptionResult, UInt64};
    use blokli_chain_indexer::state::{IndexerEvent, RedeemTicketDetailsInfo};
    use blokli_db::{BlokliDbGeneralModelOperations, db::BlokliDb};
    use blokli_db_entity::{
        hopr_safe_contract, hopr_safe_contract_state, service_entry, service_entry_state, service_registry_config,
        service_type,
    };
    use futures::{StreamExt, pin_mut, stream};
    use hopr_types::primitive::traits::BytesRepresentable;
    use sea_orm::{ActiveModelTrait, Set};

    use super::*;
    use crate::schema::GasMultiplier;

    #[tokio::test]
    async fn safe_allowance_stream_emits_the_initial_value_then_changes_of_that_safe() -> anyhow::Result<()> {
        let safe = Address::from([0x5a; 20]);
        let update = |safe, amount| {
            Arc::new(PublishedEvent::new(IndexerEvent::SafeHoprAllowanceUpdated {
                safe,
                allowance: PrimitiveHoprBalance::new_base(amount),
            }))
        };
        let next =
            |item: Option<Result<PrimitiveHoprBalance>>| item.transpose().map_err(|e| anyhow::anyhow!(e.message));
        let latency_before = metrics::emit_latency_observations();
        let (events_tx, events) = broadcast(16);
        let (shutdown_tx, shutdown) = broadcast(1);
        let stream = safe_allowance_stream(
            safe,
            async { Ok(PrimitiveHoprBalance::new_base(100)) },
            events,
            shutdown,
        );
        pin_mut!(stream);

        assert_eq!(next(stream.next().await)?, Some(PrimitiveHoprBalance::new_base(100)));
        events_tx.broadcast(update(Address::from([0x77; 20]), 1)).await?; // another Safe
        events_tx.broadcast(update(safe, 100)).await?; // same value
        events_tx.broadcast(update(safe, 62)).await?;
        assert_eq!(next(stream.next().await)?, Some(PrimitiveHoprBalance::new_base(62)));
        // Other tests may also record latencies concurrently, so only a lower bound is asserted.
        assert!(metrics::emit_latency_observations() > latency_before);
        drop(events_tx);
        assert_eq!(next(stream.next().await)?, None, "a closed bus ends the stream");
        drop(shutdown_tx);
        Ok(())
    }

    #[tokio::test]
    async fn safe_allowance_stream_reports_failures_and_stops_on_shutdown() -> anyhow::Result<()> {
        let safe = Address::from([0x5a; 20]);
        let start = |initial: futures::future::BoxFuture<'static, Result<PrimitiveHoprBalance>>| {
            let (mut events_tx, events) = broadcast::<Arc<PublishedEvent>>(1);
            events_tx.set_overflow(true);
            let (shutdown_tx, shutdown) = broadcast(1);
            (
                Box::pin(safe_allowance_stream(safe, initial, events, shutdown)),
                events_tx,
                shutdown_tx,
            )
        };

        // A failed first read is returned as the error.
        let (mut failed, _events_tx, _shutdown_tx) =
            start(Box::pin(async { Err(async_graphql::Error::new("rpc down")) }));
        assert_eq!(
            failed.next().await.and_then(Result::err).map(|e| e.message).as_deref(),
            Some("rpc down")
        );

        // A shutdown during the first read ends the stream before anything is sent.
        let (mut pending, _events_tx, shutdown_tx) = start(Box::pin(futures::future::pending()));
        shutdown_tx.broadcast(()).await?;
        assert!(pending.next().await.is_none());

        // Lag ends the stream with SUBSCRIPTION_LAGGED.
        let lost_before = metrics::events_lost();
        let (mut lagged, events_tx, _shutdown_tx) = start(Box::pin(async { Ok(PrimitiveHoprBalance::new_base(1)) }));
        assert!(lagged.next().await.is_some_and(|item| item.is_ok()));
        for amount in [2, 3] {
            events_tx
                .broadcast(Arc::new(PublishedEvent::new(IndexerEvent::SafeHoprAllowanceUpdated {
                    safe,
                    allowance: PrimitiveHoprBalance::new_base(amount),
                })))
                .await?;
        }
        let code = lagged
            .next()
            .await
            .and_then(Result::err)
            .and_then(|e| e.extensions)
            .and_then(|ext| ext.get("code").cloned());
        assert_eq!(
            code,
            Some(async_graphql::Value::from(errors::codes::SUBSCRIPTION_LAGGED))
        );
        // Other tests may also lose events concurrently, so only a lower bound is asserted.
        assert!(metrics::events_lost() > lost_before);
        Ok(())
    }

    // Dummy Query root
    #[derive(Default)]
    struct DummyQuery;
    #[Object]
    impl DummyQuery {
        async fn dummy(&self) -> bool {
            true
        }
    }

    fn curvy_committed_note(block: u64) -> CurvyCommittedNote {
        CurvyCommittedNote {
            batch_index: Hex32(format!("0x{:064x}", 1)),
            note_id: Hex32(format!("0x{block:064x}")),
            leaf_index: UInt64(block),
            position: CurvyEventPosition {
                transaction_hash: Hex32(format!("0x{:064x}", block)),
                block_hash: Hex32(format!("0x{:064x}", block)),
                block: UInt64(block),
                transaction_index: UInt64(0),
                log_index: UInt64(0),
                event_item_index: UInt64(0),
            },
        }
    }

    #[tokio::test]
    async fn test_curvy_event_stream_reports_event_bus_lag() -> anyhow::Result<()> {
        let (mut event_sender, event_receiver) = broadcast(1);
        event_sender.set_overflow(true);
        let (_shutdown_sender, shutdown_receiver) = broadcast(1);
        event_sender
            .try_broadcast(Arc::new(PublishedEvent::new(IndexerEvent::CurvyCommittedNote(
                curvy_committed_note(1),
            ))))
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        event_sender
            .try_broadcast(Arc::new(PublishedEvent::new(IndexerEvent::CurvyCommittedNote(
                curvy_committed_note(2),
            ))))
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;

        let events = curvy_event_stream(
            stream::empty(),
            event_receiver,
            shutdown_receiver,
            None,
            |event| match event {
                IndexerEvent::CurvyCommittedNote(event) => Some(event.clone()),
                _ => None,
            },
        );
        pin_mut!(events);
        let error = events
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("Curvy event stream ended without reporting lag"))?
            .expect_err("overflow must terminate the Curvy subscription with an error");

        assert!(error.message.contains("missed 1 events"));
        Ok(())
    }

    #[tokio::test]
    async fn test_delivered_event_records_its_publish_to_emit_latency() -> anyhow::Result<()> {
        let (event_sender, event_receiver) = broadcast(4);
        let (_shutdown_sender, shutdown_receiver) = broadcast(1);
        event_sender
            .try_broadcast(Arc::new(PublishedEvent::new(IndexerEvent::CurvyCommittedNote(
                curvy_committed_note(1),
            ))))
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let observations_before = metrics::emit_latency_observations();

        let events = curvy_event_stream(
            stream::empty(),
            event_receiver,
            shutdown_receiver,
            None,
            |event| match event {
                IndexerEvent::CurvyCommittedNote(event) => Some(event.clone()),
                _ => None,
            },
        );
        pin_mut!(events);
        assert!(events.next().await.is_some_and(|result| result.is_ok()));

        // Other tests may also deliver events concurrently, so only a lower bound is asserted.
        assert!(metrics::emit_latency_observations() > observations_before);
        Ok(())
    }

    #[tokio::test]
    async fn test_lagging_receiver_increases_lost_events_counter() -> anyhow::Result<()> {
        let (mut event_sender, event_receiver) = broadcast(1);
        event_sender.set_overflow(true);
        let (_shutdown_sender, shutdown_receiver) = broadcast(1);
        // The receiver does not read while four events are published into a bus of capacity one.
        for block in 1..=4 {
            event_sender
                .try_broadcast(Arc::new(PublishedEvent::new(IndexerEvent::CurvyCommittedNote(
                    curvy_committed_note(block),
                ))))
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        let lost_before = metrics::events_lost();

        let events = curvy_event_stream(
            stream::empty(),
            event_receiver,
            shutdown_receiver,
            None,
            |event| match event {
                IndexerEvent::CurvyCommittedNote(event) => Some(event.clone()),
                _ => None,
            },
        );
        pin_mut!(events);
        assert!(events.next().await.is_some_and(|result| result.is_err()));

        // Other tests may also lose events concurrently, so only a lower bound is asserted.
        assert!(metrics::events_lost() >= lost_before + 3);
        Ok(())
    }

    #[tokio::test]
    async fn test_curvy_event_stream_observes_shutdown_during_history() -> anyhow::Result<()> {
        let (_event_sender, event_receiver) = broadcast(1);
        let (shutdown_sender, shutdown_receiver) = broadcast(1);
        shutdown_sender
            .try_broadcast(())
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let historical = stream::iter([Ok::<_, async_graphql::Error>(curvy_committed_note(1))]);

        let events = curvy_event_stream(
            historical,
            event_receiver,
            shutdown_receiver,
            None,
            |event| match event {
                IndexerEvent::CurvyCommittedNote(event) => Some(event.clone()),
                _ => None,
            },
        );
        pin_mut!(events);

        assert!(events.next().await.is_none());
        Ok(())
    }

    // Helper: Create test channel in database
    async fn create_test_channel(
        db: &DatabaseConnection,
        source: i64,
        destination: i64,
        concrete_id: &str,
    ) -> anyhow::Result<i64> {
        let channel = blokli_db_entity::channel::ActiveModel {
            id: Default::default(),
            source: Set(source),
            destination: Set(destination),
            concrete_channel_id: Set(concrete_id.to_string()),
        };

        let result = channel.insert(db).await?;
        Ok(result.id)
    }

    // Helper: Create test account in database
    // Also creates an initial account_state record so the account_current view returns it.
    async fn create_test_account(db: &DatabaseConnection, chain_key: Vec<u8>, packet_key: &str) -> anyhow::Result<i64> {
        let account = blokli_db_entity::account::ActiveModel {
            id: Default::default(),
            chain_key: Set(chain_key),
            packet_key: Set(packet_key.to_string()),
            published_block: Set(0),
            published_tx_index: Set(0),
            published_log_index: Set(0),
        };

        let result = account.insert(db).await?;

        // Insert initial account_state so account appears in account_current view
        let state = blokli_db_entity::account_state::ActiveModel {
            id: Default::default(),
            account_id: Set(result.id),
            safe_address: Set(None),
            published_block: Set(0),
            published_tx_index: Set(0),
            published_log_index: Set(0),
        };
        state.insert(db).await?;

        Ok(result.id)
    }

    // Helper: Insert channel_state
    async fn insert_channel_state(
        db: &DatabaseConnection,
        channel_id: i64,
        block: i64,
        tx_index: i64,
        log_index: i64,
        balance: Vec<u8>,
        status: i16,
    ) -> anyhow::Result<i64> {
        let state = blokli_db_entity::channel_state::ActiveModel {
            id: Default::default(),
            channel_id: Set(channel_id),
            balance: Set(balance),
            status: Set(status),
            epoch: Set(0),
            ticket_index: Set(0),
            closure_time: Set(None),
            corrupted_state: Set(false),
            published_block: Set(block),
            published_tx_index: Set(tx_index),
            published_log_index: Set(log_index),
            reorg_correction: Set(false),
        };

        let result = state.insert(db).await?;
        Ok(result.id)
    }

    // Helper: Initialize chain_info with watermark
    async fn init_chain_info(db: &DatabaseConnection, block: i64, tx_index: i64, log_index: i64) -> anyhow::Result<()> {
        // Delete any existing chain_info to ensure test isolation
        chain_info::Entity::delete_many().exec(db).await?;

        let chain_info = chain_info::ActiveModel {
            id: Set(1),
            last_indexed_block: Set(block),
            last_indexed_tx_index: Set(Some(tx_index)),
            last_indexed_log_index: Set(Some(log_index)),
            ticket_price: Set(None),
            key_binding_fee: Set(None),
            channels_dst: Set(None),
            ledger_dst: Set(None),
            safe_registry_dst: Set(None),
            min_incoming_ticket_win_prob: Set(0.0),
            channel_closure_grace_period: Set(None),
            ..Default::default()
        };

        chain_info.insert(db).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_capture_watermark_returns_correct_position() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info with specific watermark
        init_chain_info(db.conn(blokli_db::TargetDb::Index), 1000, 5, 3)
            .await
            .unwrap();

        // Capture watermark
        let (watermark, _event_rx, _shutdown_rx) =
            capture_watermark_synchronized(&indexer_state, db.conn(blokli_db::TargetDb::Index))
                .await
                .unwrap();

        // Verify watermark matches chain_info
        assert_eq!(watermark.block, 1000);
        assert_eq!(watermark.tx_index, 5);
        assert_eq!(watermark.log_index, 3);
    }

    #[tokio::test]
    async fn test_capture_watermark_subscribes_to_event_bus() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        init_chain_info(db.conn(blokli_db::TargetDb::Index), 100, 0, 0)
            .await
            .unwrap();

        // Capture watermark (subscribes to event bus)
        let (_watermark, mut event_rx, _shutdown_rx) =
            capture_watermark_synchronized(&indexer_state, db.conn(blokli_db::TargetDb::Index))
                .await
                .unwrap();

        // Create a test account for the event
        let test_account = Account {
            keyid: 1,
            chain_key: "0x1111".to_string(),
            packet_key: "peer1".to_string(),
            safe_address: None,
            multi_addresses: vec![],
        };

        // Publish event to bus
        indexer_state.publish_event(IndexerEvent::AccountUpdated(test_account.clone()));

        // Verify subscriber receives the event
        let received = event_rx.recv().await.unwrap();
        assert!(matches!(received.event(), IndexerEvent::AccountUpdated(_)));
    }

    #[tokio::test]
    async fn test_capture_watermark_fails_when_chain_info_missing() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Ensure chain_info does NOT exist (delete any from previous tests)
        chain_info::Entity::delete_many()
            .exec(db.conn(blokli_db::TargetDb::Index))
            .await
            .unwrap();

        // Do NOT initialize chain_info - should fail
        let result = capture_watermark_synchronized(&indexer_state, db.conn(blokli_db::TargetDb::Index)).await;

        assert!(result.is_err());
        let error = result.unwrap_err();
        // Check that the error message contains expected content (from error_builders::not_found)
        assert!(
            error.message.contains("chain_info") && error.message.contains("not found"),
            "Expected error about chain_info not found, got: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_empty_db() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        // No channels exist - should return empty
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_finds_open_channel() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create accounts
        let source_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        let dest_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();

        // Create channel
        let channel_id = create_test_channel(db.conn(blokli_db::TargetDb::Index), source_id, dest_id, "0xabc123")
            .await
            .unwrap();

        // Insert OPEN channel state (status = 1) at block 50
        insert_channel_state(
            db.conn(blokli_db::TargetDb::Index),
            channel_id,
            50,
            0,
            0,
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // 12 bytes balance
            1,                                        // OPEN status
        )
        .await
        .unwrap();

        // Query at block 100 (after channel opened)
        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        // Should find 1 open channel
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].channel.concrete_channel_id, "0xabc123");
        assert_eq!(result[0].channel.status, blokli_api_types::ChannelStatus::Open);
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_includes_pending_to_close_channels() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create accounts
        let source_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        let dest_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();

        // Create channel
        let channel_id = create_test_channel(db.conn(blokli_db::TargetDb::Index), source_id, dest_id, "0xabc123")
            .await
            .unwrap();

        // Insert PENDING_TO_CLOSE channel state (status = 2) at block 50
        insert_channel_state(
            db.conn(blokli_db::TargetDb::Index),
            channel_id,
            50,
            0,
            0,
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            2, // PENDING_TO_CLOSE status
        )
        .await
        .unwrap();

        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        // Pending-to-close channel should be returned in the initial snapshot
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].channel.concrete_channel_id, "0xabc123");
        assert_eq!(
            result[0].channel.status,
            blokli_api_types::ChannelStatus::PendingToClose
        );
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_excludes_closed_channels() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create accounts
        let source_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        let dest_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();

        // Create channel
        let channel_id = create_test_channel(db.conn(blokli_db::TargetDb::Index), source_id, dest_id, "0xabc123")
            .await
            .unwrap();

        // Insert CLOSED channel state (status = 0)
        insert_channel_state(
            db.conn(blokli_db::TargetDb::Index),
            channel_id,
            50,
            0,
            0,
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            0, // CLOSED status
        )
        .await
        .unwrap();

        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        // Closed channel should not be returned
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_respects_position() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create accounts
        let source_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        let dest_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();

        // Create channel
        let channel_id = create_test_channel(db.conn(blokli_db::TargetDb::Index), source_id, dest_id, "0xabc123")
            .await
            .unwrap();

        // Insert channel state at block 150 (after watermark)
        insert_channel_state(
            db.conn(blokli_db::TargetDb::Index),
            channel_id,
            150,
            0,
            0,
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            1, // OPEN
        )
        .await
        .unwrap();

        // Query at block 100 (before channel opened)
        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        // Channel opened after watermark - should not be included
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_uses_latest_state() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create accounts
        let source_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        let dest_id = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();

        // Create channel
        let channel_id = create_test_channel(db.conn(blokli_db::TargetDb::Index), source_id, dest_id, "0xabc123")
            .await
            .unwrap();

        // Insert multiple states for same channel
        // Note: Balance bytes must be big-endian (most significant byte first)
        insert_channel_state(
            db.conn(blokli_db::TargetDb::Index),
            channel_id,
            50,
            0,
            0,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], // balance = 1 (big-endian)
            1,                                        // OPEN
        )
        .await
        .unwrap();

        insert_channel_state(
            db.conn(blokli_db::TargetDb::Index),
            channel_id,
            75,
            0,
            0,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2], // balance = 2 (updated, big-endian)
            1,                                        // Still OPEN
        )
        .await
        .unwrap();

        // Query at block 100
        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        // Should return channel with latest balance (2 wei, not 2 HOPR)
        assert_eq!(result.len(), 1);
        // Balance is 2 wei with token identifier
        assert_eq!(result[0].channel.balance.0, "0.000000000000000002 wxHOPR");
    }

    /// Creates a channel whose states are `(block, status)`, each with the block number as balance
    async fn channel_with_states(db: &DatabaseConnection, states: &[(i64, i16)]) -> i64 {
        let source_id = create_test_account(db, vec![1; 20], "peer1").await.unwrap();
        let dest_id = create_test_account(db, vec![2; 20], "peer2").await.unwrap();
        let channel_id = create_test_channel(db, source_id, dest_id, "abc123").await.unwrap();
        for &(block, status) in states {
            let mut balance = vec![0u8; 12];
            balance[11] = u8::try_from(block).unwrap();
            insert_channel_state(db, channel_id, block, 0, 0, balance, status)
                .await
                .unwrap();
        }
        channel_id
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_ignores_states_after_the_watermark() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let conn = db.conn(blokli_db::TargetDb::Index);
        // Open at block 50, closed at block 150: at block 100 the channel is still open
        channel_with_states(conn, &[(50, 1), (150, 0)]).await;

        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };
        let result = query_channels_at_watermark(conn, &watermark).await.unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].channel.balance.0, "0.00000000000000005 wxHOPR");
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_with_filters_filters_on_the_latest_state_only() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let conn = db.conn(blokli_db::TargetDb::Index);
        // Open at block 50, closed at block 75: an older OPEN state must not match an OPEN filter
        channel_with_states(conn, &[(50, 1), (75, 0)]).await;

        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };
        let result = query_channels_at_watermark_with_filters(
            conn,
            &watermark,
            None,
            None,
            None,
            Some(blokli_api_types::ChannelStatus::Open),
        )
        .await
        .unwrap();

        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn test_query_channels_at_watermark_returns_all_channels() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create 5 open channels
        for i in 0u8..5 {
            let source_id = create_test_account(
                db.conn(blokli_db::TargetDb::Index),
                vec![i; 20],
                &format!("peer{}_src", i),
            )
            .await
            .unwrap();
            let dest_id = create_test_account(
                db.conn(blokli_db::TargetDb::Index),
                vec![i + 10; 20],
                &format!("peer{}_dst", i),
            )
            .await
            .unwrap();

            let channel_id = create_test_channel(
                db.conn(blokli_db::TargetDb::Index),
                source_id,
                dest_id,
                &format!("0xchannel{}", i),
            )
            .await
            .unwrap();

            insert_channel_state(
                db.conn(blokli_db::TargetDb::Index),
                channel_id,
                50,
                0,
                i as i64,
                vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                1, // OPEN
            )
            .await
            .unwrap();
        }

        let watermark = Watermark {
            block: 100,
            tx_index: 0,
            log_index: 0,
        };

        let result = query_channels_at_watermark(db.conn(blokli_db::TargetDb::Index), &watermark)
            .await
            .unwrap();

        assert_eq!(result.len(), 5);
    }

    // Tests for fetch_channel_update removed - events now contain complete data
    // No need to fetch from database as IndexerEvent contains full ChannelUpdate

    #[tokio::test]
    async fn test_watermark_struct_fields() {
        let watermark = Watermark {
            block: 12345,
            tx_index: 67,
            log_index: 89,
        };

        assert_eq!(watermark.block, 12345);
        assert_eq!(watermark.tx_index, 67);
        assert_eq!(watermark.log_index, 89);
    }

    #[tokio::test]
    async fn test_fetch_filtered_accounts_filters_by_keyid() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        // Create 3 accounts
        let id1 = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        let _id2 = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();
        let _id3 = create_test_account(db.conn(blokli_db::TargetDb::Index), vec![3; 20], "peer3")
            .await
            .unwrap();

        // Filter by specific keyid
        let result =
            SubscriptionRoot::fetch_filtered_accounts(db.conn(blokli_db::TargetDb::Index), Some(id1), None, None)
                .await
                .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].keyid, id1);
    }

    #[tokio::test]
    async fn test_fetch_filtered_accounts_filters_by_packet_key() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();

        // Filter by packet_key
        let result = SubscriptionRoot::fetch_filtered_accounts(
            db.conn(blokli_db::TargetDb::Index),
            None,
            Some("peer1".to_string()),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].packet_key, "peer1");
    }

    #[tokio::test]
    async fn test_fetch_filtered_accounts_returns_all_when_no_filters() {
        let db = BlokliDb::new_in_memory().await.unwrap();

        create_test_account(db.conn(blokli_db::TargetDb::Index), vec![1; 20], "peer1")
            .await
            .unwrap();
        create_test_account(db.conn(blokli_db::TargetDb::Index), vec![2; 20], "peer2")
            .await
            .unwrap();
        create_test_account(db.conn(blokli_db::TargetDb::Index), vec![3; 20], "peer3")
            .await
            .unwrap();

        // No filters - should return all
        let result = SubscriptionRoot::fetch_filtered_accounts(db.conn(blokli_db::TargetDb::Index), None, None, None)
            .await
            .unwrap();

        assert_eq!(result.len(), 3);
    }

    #[tokio::test]
    async fn test_key_binding_fee_updated_subscription() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info with a keybinding fee
        let starting_fee = 12345u16;

        chain_info::Entity::delete_many()
            .exec(db.conn(blokli_db::TargetDb::Index))
            .await
            .unwrap();

        let chain_info = chain_info::ActiveModel {
            id: Set(1),
            last_indexed_block: Set(100),
            last_indexed_tx_index: Set(Some(0)),
            last_indexed_log_index: Set(Some(0)),
            ticket_price: Set(None),
            key_binding_fee: Set(Some(starting_fee.to_be_bytes().into())),
            channels_dst: Set(None),
            ledger_dst: Set(None),
            safe_registry_dst: Set(None),
            min_incoming_ticket_win_prob: Set(0.0),
            channel_closure_grace_period: Set(None),
            ..Default::default()
        };
        chain_info.insert(db.conn(blokli_db::TargetDb::Index)).await.unwrap();

        // Setup schema
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(db.conn(blokli_db::TargetDb::Index).clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();

        let query = "subscription { keyBindingFeeUpdated }";
        let stream = schema.execute_stream(query);
        let mut stream = stream.boxed();

        // 1. Expect initial value
        let response = stream.next().await.expect("Stream should return initial value");
        let data = response.into_result().expect("Response should be ok").data;
        // Balance is expected in format: "amount unit" (e.g., "0.000000000000012345 wxHOPR")
        let expected_fee = PrimitiveHoprBalance::from_be_bytes(starting_fee.to_be_bytes()).to_string();
        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({ "keyBindingFeeUpdated": expected_fee })).unwrap()
        );

        // 2. Publish update via event bus
        let new_fee = "67890".to_string();
        indexer_state.publish_event(IndexerEvent::KeyBindingFeeUpdated(TokenValueString(new_fee.clone())));

        // 3. Expect update
        let response = stream.next().await.expect("Stream should return update");
        let data = response.into_result().expect("Response should be ok").data;
        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({ "keyBindingFeeUpdated": new_fee })).unwrap()
        );
    }

    #[tokio::test]
    async fn test_safe_deployed_subscription_yields_on_event() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info
        init_chain_info(db.conn(blokli_db::TargetDb::Index), 100, 0, 0)
            .await
            .unwrap();

        // Create a test safe in the database (identity + state)
        let safe_address = vec![1; 20];
        let module_address = vec![2; 20];
        let chain_key = vec![3; 20];

        // Create identity
        let safe_identity = hopr_safe_contract::ActiveModel {
            id: Default::default(),
            address: Set(safe_address.clone()),
        };
        let identity = safe_identity.insert(db.conn(blokli_db::TargetDb::Index)).await.unwrap();

        // Create state
        let safe_state = hopr_safe_contract_state::ActiveModel {
            id: Default::default(),
            hopr_safe_contract_id: Set(identity.id),
            module_address: Set(module_address.clone()),
            chain_key: Set(chain_key.clone()),
            published_block: Set(100),
            published_tx_index: Set(0),
            published_log_index: Set(0),
            owners_synced_block: Default::default(),
        };
        safe_state.insert(db.conn(blokli_db::TargetDb::Index)).await.unwrap();

        // Setup schema
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(db.conn(blokli_db::TargetDb::Index).clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();

        let query = "subscription { safeDeployed { address moduleAddress chainKey } }";
        let stream = schema.execute_stream(query);
        let mut stream = stream.boxed();

        // Spawn task to publish event after a brief delay, allowing subscription to start listening
        let indexer_state_clone = indexer_state.clone();
        let safe_addr_copy = safe_address.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let safe_addr = Address::new(&safe_addr_copy);
            indexer_state_clone.publish_event(IndexerEvent::SafeDeployed(safe_addr));
        });

        // Expect safe object in stream with timeout
        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for safe deployed event")
            .expect("Stream should return safe deployed");
        let data = response.into_result().expect("Response should be ok").data;

        let expected_address = Address::new(&safe_address).to_hex();
        let expected_module = Address::new(&module_address).to_hex();
        let expected_chain_key = Address::new(&chain_key).to_hex();

        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({
                "safeDeployed": {
                    "address": expected_address,
                    "moduleAddress": expected_module,
                    "chainKey": expected_chain_key,
                }
            }))
            .unwrap()
        );
    }

    #[tokio::test]
    async fn test_safe_deployed_subscription_initial_behavior_no_events() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info
        init_chain_info(db.conn(blokli_db::TargetDb::Index), 100, 0, 0)
            .await
            .unwrap();

        // Setup schema
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(db.conn(blokli_db::TargetDb::Index).clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();

        let query = "subscription { safeDeployed { address } }";
        let stream = schema.execute_stream(query);
        let mut stream = stream.boxed();

        // No events emitted, stream should not yield until event occurs
        // Use timeout to ensure stream doesn't immediately produce items
        let timeout_result = tokio::time::timeout(Duration::from_millis(100), stream.next()).await;

        // Should timeout waiting for event, confirming stream is waiting
        assert!(
            timeout_result.is_err(),
            "Stream should not yield items before SafeDeployed events"
        );
    }

    #[tokio::test]
    async fn test_safe_deployed_subscription_safe_not_found() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info
        init_chain_info(db.conn(blokli_db::TargetDb::Index), 100, 0, 0)
            .await
            .unwrap();

        // Setup schema
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(db.conn(blokli_db::TargetDb::Index).clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();

        let query = "subscription { safeDeployed { address } }";
        let stream = schema.execute_stream(query);
        let mut stream = stream.boxed();

        // Emit SafeDeployed event for address that is NOT in the database
        let non_existent_address = Address::new(&[99; 20]);
        indexer_state.publish_event(IndexerEvent::SafeDeployed(non_existent_address));

        // Stream should not yield an item (safe not found logged, stream continues)
        let timeout_result = tokio::time::timeout(Duration::from_millis(200), stream.next()).await;

        // Should timeout because no item is yielded for missing safe
        // (error is logged, stream continues waiting for next event)
        assert!(
            timeout_result.is_err(),
            "Stream should not yield when safe is not in database"
        );
    }

    #[tokio::test]
    async fn test_safe_deployed_subscription_multiple_events() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info
        init_chain_info(db.conn(blokli_db::TargetDb::Index), 100, 0, 0)
            .await
            .unwrap();

        // Create two test safes in the database (identity + state)
        let safe_address_1 = vec![1; 20];
        let module_address_1 = vec![2; 20];
        let chain_key_1 = vec![3; 20];

        // Create identity 1
        let safe_identity_1 = hopr_safe_contract::ActiveModel {
            id: Default::default(),
            address: Set(safe_address_1.clone()),
        };
        let identity_1 = safe_identity_1
            .insert(db.conn(blokli_db::TargetDb::Index))
            .await
            .unwrap();

        // Create state 1
        let safe_state_1 = hopr_safe_contract_state::ActiveModel {
            id: Default::default(),
            hopr_safe_contract_id: Set(identity_1.id),
            module_address: Set(module_address_1.clone()),
            chain_key: Set(chain_key_1.clone()),
            published_block: Set(100),
            published_tx_index: Set(0),
            published_log_index: Set(0),
            owners_synced_block: Default::default(),
        };
        safe_state_1.insert(db.conn(blokli_db::TargetDb::Index)).await.unwrap();

        let safe_address_2 = vec![4; 20];
        let module_address_2 = vec![5; 20];
        let chain_key_2 = vec![6; 20];

        // Create identity 2
        let safe_identity_2 = hopr_safe_contract::ActiveModel {
            id: Default::default(),
            address: Set(safe_address_2.clone()),
        };
        let identity_2 = safe_identity_2
            .insert(db.conn(blokli_db::TargetDb::Index))
            .await
            .unwrap();

        // Create state 2
        let safe_state_2 = hopr_safe_contract_state::ActiveModel {
            id: Default::default(),
            hopr_safe_contract_id: Set(identity_2.id),
            module_address: Set(module_address_2.clone()),
            chain_key: Set(chain_key_2.clone()),
            published_block: Set(101),
            published_tx_index: Set(0),
            published_log_index: Set(0),
            owners_synced_block: Default::default(),
        };
        safe_state_2.insert(db.conn(blokli_db::TargetDb::Index)).await.unwrap();

        // Setup schema
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(db.conn(blokli_db::TargetDb::Index).clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();

        let query = "subscription { safeDeployed { address } }";
        let stream = schema.execute_stream(query);
        let mut stream = stream.boxed();

        // Spawn task to emit events after a brief delay
        let indexer_state_clone = indexer_state.clone();
        let safe_addr_1_copy = safe_address_1.clone();
        let safe_addr_2_copy = safe_address_2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let safe_addr_1 = Address::new(&safe_addr_1_copy);
            indexer_state_clone.publish_event(IndexerEvent::SafeDeployed(safe_addr_1));
            tokio::time::sleep(Duration::from_millis(50)).await;
            let safe_addr_2 = Address::new(&safe_addr_2_copy);
            indexer_state_clone.publish_event(IndexerEvent::SafeDeployed(safe_addr_2));
        });

        // Expect first safe
        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for first safe")
            .expect("Stream should return first safe");
        let data = response.into_result().expect("Response should be ok").data;
        let expected_address_1 = Address::new(&safe_address_1).to_hex();
        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({
                "safeDeployed": { "address": expected_address_1 }
            }))
            .unwrap()
        );

        // Expect second safe
        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for second safe")
            .expect("Stream should return second safe");
        let data = response.into_result().expect("Response should be ok").data;
        let expected_address_2 = Address::new(&safe_address_2).to_hex();
        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({
                "safeDeployed": { "address": expected_address_2 }
            }))
            .unwrap()
        );
    }

    #[tokio::test]
    async fn test_matches_channel_filters_all_match() {
        let channel = Channel {
            concrete_channel_id: "abc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        let result = matches_channel_filters(
            &channel,
            Some(1),
            Some(2),
            Some("abc123"),
            Some(blokli_api_types::ChannelStatus::Open),
        );

        assert!(result, "Channel should match all filters");
    }

    #[tokio::test]
    async fn test_matches_channel_filters_normalizes_concrete_id() {
        let channel = Channel {
            concrete_channel_id: "abc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        // Test that "0xabc123" matches "abc123"
        let result = matches_channel_filters(&channel, None, None, Some("0xabc123"), None);
        assert!(result, "0xabc123 should match abc123 after normalization");

        // Test that "abc123" matches "0xabc123"
        let channel_with_prefix = Channel {
            concrete_channel_id: "0xabc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        let result = matches_channel_filters(&channel_with_prefix, None, None, Some("abc123"), None);
        assert!(result, "abc123 should match 0xabc123 after normalization");
    }

    #[tokio::test]
    async fn test_matches_channel_filters_source_mismatch() {
        let channel = Channel {
            concrete_channel_id: "abc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        let result = matches_channel_filters(&channel, Some(999), None, None, None);
        assert!(!result, "Channel should not match when source filter doesn't match");
    }

    #[tokio::test]
    async fn test_matches_channel_filters_destination_mismatch() {
        let channel = Channel {
            concrete_channel_id: "abc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        let result = matches_channel_filters(&channel, None, Some(999), None, None);
        assert!(
            !result,
            "Channel should not match when destination filter doesn't match"
        );
    }

    #[tokio::test]
    async fn test_matches_channel_filters_status_mismatch() {
        let channel = Channel {
            concrete_channel_id: "abc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        let result = matches_channel_filters(
            &channel,
            None,
            None,
            None,
            Some(blokli_api_types::ChannelStatus::Closed),
        );
        assert!(!result, "Channel should not match when status filter doesn't match");
    }

    #[tokio::test]
    async fn test_matches_channel_filters_no_filters() {
        let channel = Channel {
            concrete_channel_id: "abc123".to_string(),
            source: 1,
            destination: 2,
            balance: TokenValueString("100 wxHOPR".to_string()),
            status: blokli_api_types::ChannelStatus::Open,
            epoch: 0,
            ticket_index: UInt64(0),
            closure_time: None,
        };

        let result = matches_channel_filters(&channel, None, None, None, None);
        assert!(result, "Channel should match when no filters are provided");
    }

    #[tokio::test]
    async fn test_safe_deployed_subscription_ignores_other_events() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);

        // Initialize chain_info
        init_chain_info(db.conn(blokli_db::TargetDb::Index), 100, 0, 0)
            .await
            .unwrap();

        // Setup schema
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(db.conn(blokli_db::TargetDb::Index).clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();

        let query = "subscription { safeDeployed { address } }";
        let stream = schema.execute_stream(query);
        let mut stream = stream.boxed();

        // Spawn task to emit non-SafeDeployed events after a brief delay
        let indexer_state_clone = indexer_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            indexer_state_clone.publish_event(IndexerEvent::KeyBindingFeeUpdated(TokenValueString("999".to_string())));
        });

        // Stream should not yield an item for non-SafeDeployed events
        let timeout_result = tokio::time::timeout(Duration::from_millis(500), stream.next()).await;

        // Should timeout because non-SafeDeployed events are ignored
        assert!(timeout_result.is_err(), "Stream should ignore non-SafeDeployed events");
    }

    #[tokio::test]
    async fn service_registry_config_subscription_emits_snapshot_then_updates() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let conn = db.conn(blokli_db::TargetDb::Index);
        service_registry_config::ActiveModel {
            id: Set(1),
            type_registration_fee: Set(vec![0; 32]),
            node_safe_registry: Set(Some(vec![0x11; Address::SIZE])),
            last_changed_block: Set(0),
            last_changed_tx_index: Set(0),
            last_changed_log_index: Set(0),
        }
        .update(conn)
        .await
        .unwrap();

        let indexer_state = IndexerState::new(10, 100);
        let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(conn.clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish();
        let mut stream = schema
            .execute_stream("subscription { serviceRegistryConfigUpdated { typeRegistrationFee nodeSafeRegistry } }")
            .boxed();

        let initial = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for initial configuration")
            .expect("subscription ended before initial configuration")
            .into_result()
            .expect("initial configuration response failed")
            .data
            .into_json()
            .expect("initial configuration must be JSON");
        assert_eq!(
            initial["serviceRegistryConfigUpdated"]["nodeSafeRegistry"],
            Address::from([0x11; Address::SIZE]).to_hex()
        );

        indexer_state.publish_event(IndexerEvent::ServiceTypeUpdated(ServiceTypeUpdate {
            kind: blokli_api_types::ServiceTypeUpdateKind::RegistryPointerChanged,
            service_type: None,
            config: None,
            registry_config: Some(ServiceRegistryConfig {
                type_registration_fee: TokenValueString("1 wxHOPR".to_string()),
                node_safe_registry: Address::from([0x22; Address::SIZE]).to_hex(),
            }),
        }));

        let updated = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for updated configuration")
            .expect("subscription ended before updated configuration")
            .into_result()
            .expect("updated configuration response failed")
            .data
            .into_json()
            .expect("updated configuration must be JSON");
        assert_eq!(
            updated["serviceRegistryConfigUpdated"]["nodeSafeRegistry"],
            Address::from([0x22; Address::SIZE]).to_hex()
        );
    }

    /// Helper to collect Phase 1 items from a subscription stream.
    ///
    /// Collects exactly `count` items, with a timeout to avoid hanging.
    /// Each item's data is converted to a serde_json::Value for easy field access.
    async fn collect_phase1_items(
        stream: &mut (impl futures::Stream<Item = async_graphql::Response> + Unpin),
        count: usize,
    ) -> Vec<serde_json::Value> {
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let response = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .expect("timeout waiting for Phase 1 item")
                .expect("stream ended early");
            let data = response.into_result().expect("response error").data;
            items.push(serde_json::to_value(data).expect("failed to convert to JSON"));
        }
        items
    }

    #[tokio::test]
    async fn test_channel_updated_phase1_shuffles_entries() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let conn = db.conn(blokli_db::TargetDb::Index);

        // Initialize chain_info watermark at block 100
        init_chain_info(conn, 100, 0, 0).await.unwrap();

        // Create 10 channels (enough for shuffle to be observable)
        for i in 0..10u8 {
            let src = create_test_account(conn, vec![i * 2 + 1; 20], &format!("src{i}"))
                .await
                .unwrap();
            let dst = create_test_account(conn, vec![i * 2 + 2; 20], &format!("dst{i}"))
                .await
                .unwrap();
            let ch = create_test_channel(conn, src, dst, &format!("ch{i:02}")).await.unwrap();
            insert_channel_state(conn, ch, 50, 0, i as i64, vec![0; 12], 1)
                .await
                .unwrap();
        }

        let query = "subscription { channelUpdated { concreteChannelId } }";

        // Run the subscription 5 times via the GraphQL schema, collect Phase 1 orderings
        let mut orderings: Vec<Vec<String>> = Vec::new();
        for _ in 0..5 {
            let indexer_state = IndexerState::new(10, 100);
            let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
                .data(conn.clone())
                .data(indexer_state)
                .data(GasMultiplier(1.0))
                .data(SubscriptionSnapshots::default())
                .finish();

            let mut stream = schema.execute_stream(query).boxed();
            let items = collect_phase1_items(&mut stream, 10).await;
            let ids: Vec<String> = items
                .iter()
                .map(|v| v["channelUpdated"]["concreteChannelId"].as_str().unwrap().to_string())
                .collect();
            orderings.push(ids);
        }

        // At least 2 of the 5 orderings should differ
        let first = &orderings[0];
        let seen_different = orderings.iter().skip(1).any(|o| o != first);
        assert!(
            seen_different,
            "5 subscription runs of 10 channels should produce at least one different Phase 1 ordering"
        );
    }

    #[tokio::test]
    async fn test_opened_channel_graph_phase1_shuffles_entries() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let conn = db.conn(blokli_db::TargetDb::Index);

        // Initialize chain_info watermark at block 100
        init_chain_info(conn, 100, 0, 0).await.unwrap();

        for i in 0..10u8 {
            let src = create_test_account(conn, vec![i * 2 + 1; 20], &format!("src{i}"))
                .await
                .unwrap();
            let dst = create_test_account(conn, vec![i * 2 + 2; 20], &format!("dst{i}"))
                .await
                .unwrap();
            let ch = create_test_channel(conn, src, dst, &format!("ch{i:02}")).await.unwrap();
            insert_channel_state(conn, ch, 50, 0, i as i64, vec![0; 12], 1)
                .await
                .unwrap();
        }

        let query = "subscription { openedChannelGraphUpdated { channel { concreteChannelId } } }";

        let mut orderings: Vec<Vec<String>> = Vec::new();
        for _ in 0..5 {
            let indexer_state = IndexerState::new(10, 100);
            let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
                .data(conn.clone())
                .data(indexer_state)
                .data(GasMultiplier(1.0))
                .data(SubscriptionSnapshots::default())
                .finish();

            let mut stream = schema.execute_stream(query).boxed();
            let items = collect_phase1_items(&mut stream, 10).await;
            let ids: Vec<String> = items
                .iter()
                .map(|v| {
                    v["openedChannelGraphUpdated"]["channel"]["concreteChannelId"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect();
            orderings.push(ids);
        }

        let first = &orderings[0];
        let seen_different = orderings.iter().skip(1).any(|o| o != first);
        assert!(
            seen_different,
            "5 subscription runs of 10 channels should produce at least one different Phase 1 ordering"
        );
    }

    #[tokio::test]
    async fn test_account_updated_phase1_shuffles_entries() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let conn = db.conn(blokli_db::TargetDb::Index);

        // Create 10 accounts
        for i in 0..10u8 {
            create_test_account(conn, vec![i + 1; 20], &format!("peer{i}"))
                .await
                .unwrap();
        }

        let query = "subscription { accountUpdated { keyid } }";

        let mut orderings: Vec<Vec<i64>> = Vec::new();
        for _ in 0..5 {
            let indexer_state = IndexerState::new(10, 100);
            let schema = Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
                .data(conn.clone())
                .data(indexer_state)
                .data(GasMultiplier(1.0))
                .data(SubscriptionSnapshots::default())
                .finish();

            let mut stream = schema.execute_stream(query).boxed();
            let items = collect_phase1_items(&mut stream, 10).await;
            let ids: Vec<i64> = items
                .iter()
                .map(|v| v["accountUpdated"]["keyid"].as_i64().unwrap())
                .collect();
            orderings.push(ids);
        }

        let first = &orderings[0];
        let seen_different = orderings.iter().skip(1).any(|o| o != first);
        assert!(
            seen_different,
            "5 subscription runs of 10 accounts should produce at least one different Phase 1 ordering"
        );
    }

    // ── match_ticket_filters ──────────────────────────────────────────────────

    const TEST_ISSUER_ADDR: &str = "0x1111111111111111111111111111111111111111";
    const TEST_RECIPIENT_ADDR: &str = "0x2222222222222222222222222222222222222222";
    const TEST_OTHER_ADDR: &str = "0x3333333333333333333333333333333333333333";
    /// Lowercase hex without 0x prefix — matches how `hex::encode` stores channel IDs.
    const TEST_CHANNEL_ID: &str = "abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234";
    const TEST_CHANNEL_ID_0X: &str = "0xabcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234";
    const TEST_CHANNEL_ID_OTHER: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn make_test_ticket_info() -> RedeemTicketDetailsInfo {
        RedeemTicketDetailsInfo {
            issuer_address: TEST_ISSUER_ADDR.to_string(),
            recipient_address: TEST_RECIPIENT_ADDR.to_string(),
            epoch: 1,
            index: 42,
            channel_id: TEST_CHANNEL_ID.to_string(),
            result: RedemptionResult::Redeemed,
        }
    }

    #[rstest::rstest]
    #[case(None, None, None, true)]
    #[case(Some(ID::from(TEST_CHANNEL_ID)), None, None, true)]
    #[case(Some(ID::from(TEST_CHANNEL_ID_0X)), None, None, true)]
    #[case(Some(ID::from(TEST_CHANNEL_ID_OTHER)), None, None, false)]
    #[case(None, Some(ID::from(TEST_ISSUER_ADDR)), None, true)]
    #[case(None, Some(ID::from(TEST_OTHER_ADDR)), None, false)]
    #[case(None, None, Some(ID::from(TEST_RECIPIENT_ADDR)), true)]
    #[case(None, None, Some(ID::from(TEST_OTHER_ADDR)), false)]
    #[case(
        Some(ID::from(TEST_CHANNEL_ID)),
        Some(ID::from(TEST_ISSUER_ADDR)),
        Some(ID::from(TEST_RECIPIENT_ADDR)),
        true
    )]
    #[case(
        Some(ID::from(TEST_CHANNEL_ID)),
        Some(ID::from(TEST_OTHER_ADDR)),
        Some(ID::from(TEST_RECIPIENT_ADDR)),
        false
    )]
    fn test_match_ticket_filters(
        #[case] channel_id: Option<ID>,
        #[case] issuer: Option<ID>,
        #[case] recipient: Option<ID>,
        #[case] expected: bool,
    ) {
        let info = make_test_ticket_info();
        assert_eq!(match_ticket_filters(&info, &channel_id, &issuer, &recipient), expected);
    }

    // ── ticketRedeemed subscription ───────────────────────────────────────────

    fn make_subscription_schema(
        conn: &DatabaseConnection,
        indexer_state: &IndexerState,
    ) -> Schema<DummyQuery, EmptyMutation, SubscriptionRoot> {
        Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(conn.clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .finish()
    }

    #[tokio::test]
    async fn test_ticket_redeemed_subscription_yields_on_event() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);
        let schema = make_subscription_schema(db.conn(blokli_db::TargetDb::Index), &indexer_state);

        let query = r#"subscription { ticketRedeemed { issuerAddress recipientAddress epoch index result } }"#;
        let mut stream = schema.execute_stream(query).boxed();

        let ticket_info = make_test_ticket_info();
        let indexer_clone = indexer_state.clone();
        let info_clone = ticket_info.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            indexer_clone.publish_event(IndexerEvent::TicketRedeemed(info_clone));
        });

        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for ticketRedeemed event")
            .expect("stream ended early");
        let data = response.into_result().expect("response error").data;

        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({
                "ticketRedeemed": {
                    "issuerAddress": TEST_ISSUER_ADDR,
                    "recipientAddress": TEST_RECIPIENT_ADDR,
                    "epoch": "1",
                    "index": "42",
                    "result": "REDEEMED"
                }
            }))
            .unwrap()
        );
    }

    #[tokio::test]
    async fn test_ticket_redeemed_subscription_filters_by_channel_id() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);
        let schema = make_subscription_schema(db.conn(blokli_db::TargetDb::Index), &indexer_state);

        let query = format!(
            r#"subscription {{ ticketRedeemed(channelId: "{}") {{ issuerAddress }} }}"#,
            TEST_CHANNEL_ID
        );
        let mut stream = schema.execute_stream(query.as_str()).boxed();

        let matching = make_test_ticket_info();
        let non_matching = RedeemTicketDetailsInfo {
            channel_id: TEST_CHANNEL_ID_OTHER.to_string(),
            ..make_test_ticket_info()
        };

        let indexer_clone = indexer_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            indexer_clone.publish_event(IndexerEvent::TicketRedeemed(non_matching));
            indexer_clone.publish_event(IndexerEvent::TicketRedeemed(matching));
        });

        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for matching ticketRedeemed event")
            .expect("stream ended early");
        let data = response.into_result().expect("response error").data;

        assert_eq!(
            data,
            async_graphql::Value::from_json(serde_json::json!({
                "ticketRedeemed": { "issuerAddress": TEST_ISSUER_ADDR }
            }))
            .unwrap()
        );
    }

    #[tokio::test]
    async fn test_ticket_redeemed_subscription_ignores_other_indexer_events() {
        let db = BlokliDb::new_in_memory().await.unwrap();
        let indexer_state = IndexerState::new(10, 100);
        let schema = make_subscription_schema(db.conn(blokli_db::TargetDb::Index), &indexer_state);

        let query = r#"subscription { ticketRedeemed { issuerAddress } }"#;
        let mut stream = schema.execute_stream(query).boxed();

        let indexer_clone = indexer_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            indexer_clone.publish_event(IndexerEvent::KeyBindingFeeUpdated(TokenValueString("999".to_string())));
        });

        let timeout_result = tokio::time::timeout(Duration::from_millis(500), stream.next()).await;
        assert!(
            timeout_result.is_err(),
            "non-TicketRedeemed events must not produce subscription items"
        );
    }

    /// Schema over `conn` whose subscriptions load their snapshots through `snapshots`
    fn snapshot_test_schema(
        conn: &DatabaseConnection,
        indexer_state: &IndexerState,
        snapshots: &SubscriptionSnapshots,
    ) -> Schema<DummyQuery, EmptyMutation, SubscriptionRoot> {
        Schema::build(DummyQuery, EmptyMutation, SubscriptionRoot)
            .data(conn.clone())
            .data(indexer_state.clone())
            .data(GasMultiplier(1.0))
            .data(snapshots.clone())
            .finish()
    }

    /// Collects the items a subscription emits until it stays quiet for a moment or ends,
    /// which is the whole snapshot when no live event is published.
    async fn collect_snapshot_items(
        schema: &Schema<DummyQuery, EmptyMutation, SubscriptionRoot>,
        query: &str,
    ) -> Vec<serde_json::Value> {
        let mut stream = schema.execute_stream(query).boxed();
        let mut items = Vec::new();
        while let Ok(Some(response)) = tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
            let data = response.into_result().expect("response error").data;
            items.push(serde_json::to_value(data).expect("failed to convert to JSON"));
        }
        items
    }

    /// Creates an open channel between two new accounts, with its state published at `block`
    async fn create_open_channel(conn: &DatabaseConnection, index: u8, block: i64) -> anyhow::Result<()> {
        let src = create_test_account(conn, vec![index * 2 + 1; 20], &format!("src{index}")).await?;
        let dst = create_test_account(conn, vec![index * 2 + 2; 20], &format!("dst{index}")).await?;
        let channel = create_test_channel(conn, src, dst, &format!("ch{index:02}")).await?;
        insert_channel_state(conn, channel, block, 0, i64::from(index), vec![0; 12], 1).await?;
        Ok(())
    }

    /// Creates a registered entry of the GVPN exit service type for a new node, with its state
    /// published at `block`
    async fn create_service_entry(conn: &DatabaseConnection, index: u8, block: i64) -> anyhow::Result<()> {
        let raw_type = ServiceType::GVPN_EXIT.as_ref().to_vec();
        let service_type_id = match service_type::Entity::find()
            .filter(service_type::Column::ServiceType.eq(raw_type.clone()))
            .one(conn)
            .await?
        {
            Some(row) => row.id,
            None => {
                service_type::ActiveModel {
                    service_type: Set(raw_type),
                    ..Default::default()
                }
                .insert(conn)
                .await?
                .id
            }
        };

        let entry = service_entry::ActiveModel {
            service_type_id: Set(service_type_id),
            node_address: Set(vec![index + 1; 20]),
            ..Default::default()
        }
        .insert(conn)
        .await?;

        service_entry_state::ActiveModel {
            service_entry_id: Set(entry.id),
            safe_address: Set(Some(vec![index + 1; 20])),
            metadata: Set(Some(vec![index; 4])),
            registered_at: Set(Some(Utc::now().into())),
            updated_at: Set(Some(Utc::now().into())),
            deregistered: Set(false),
            published_block: Set(block),
            published_tx_index: Set(0),
            published_log_index: Set(i64::from(index)),
            ..Default::default()
        }
        .insert(conn)
        .await?;
        Ok(())
    }

    /// Inserts one Curvy pending note at a chain position
    async fn create_curvy_pending_note_at(
        conn: &DatabaseConnection,
        index: u8,
        block: i64,
        tx_index: i64,
        log_index: i64,
        event_item_index: i64,
    ) -> anyhow::Result<()> {
        curvy_pending_note::ActiveModel {
            note_id: Set(vec![index; 32]),
            ephemeral_key_x: Set(vec![index; 32]),
            ephemeral_key_y: Set(vec![index; 32]),
            view_tag: Set(i64::from(index)),
            token_id: Set(vec![index; 32]),
            amount: Set(vec![index; 32]),
            is_plaintext: Set(false),
            event_item_index: Set(event_item_index),
            chain_tx_hash: Set(vec![index; 32]),
            block_hash: Set(vec![index; 32]),
            published_block: Set(block),
            published_tx_index: Set(tx_index),
            published_log_index: Set(log_index),
            ..Default::default()
        }
        .insert(conn)
        .await?;
        Ok(())
    }

    /// Inserts one Curvy pending note published at `block`
    async fn create_curvy_pending_note(conn: &DatabaseConnection, index: u8, block: i64) -> anyhow::Result<()> {
        create_curvy_pending_note_at(conn, index, block, 0, i64::from(index), 0).await
    }

    const GRAPH_SNAPSHOT_QUERY: &str = "subscription { openedChannelGraphUpdated { channel { concreteChannelId } } }";
    const ACCOUNT_SNAPSHOT_QUERY: &str = "subscription { accountUpdated { keyid } }";
    const CHANNEL_SNAPSHOT_QUERY: &str = "subscription { channelUpdated { concreteChannelId } }";
    const SERVICE_SNAPSHOT_QUERY: &str = "subscription { serviceUpdated { node } }";

    #[tokio::test]
    async fn test_capture_snapshot_point_pairs_the_block_with_the_reorg_epoch() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 3, 7).await?;
        let indexer_state = IndexerState::new(10, 100);

        let (_, before_reorg, ..) = capture_snapshot_point_synchronized(&indexer_state, conn)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        indexer_state.signal_shutdown();
        let (_, after_reorg, ..) = capture_snapshot_point_synchronized(&indexer_state, conn)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        assert_eq!(
            before_reorg,
            SnapshotPoint {
                reorg_epoch: 0,
                block: 100,
                tx_index: 3,
                log_index: 7,
                failed_indexed_block_updates: 0,
            }
        );
        assert_eq!(
            after_reorg,
            SnapshotPoint {
                reorg_epoch: 1,
                block: 100,
                tx_index: 3,
                log_index: 7,
                failed_indexed_block_updates: 0,
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_capture_snapshot_point_changes_after_a_failed_indexed_block_update() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 3, 7).await?;
        let indexer_state = IndexerState::new(10, 100);

        let (_, before_failed_update, ..) = capture_snapshot_point_synchronized(&indexer_state, conn)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        indexer_state.mark_indexed_block_update_failed();
        let (_, after_failed_update, ..) = capture_snapshot_point_synchronized(&indexer_state, conn)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        assert_eq!(
            before_failed_update,
            SnapshotPoint {
                reorg_epoch: 0,
                block: 100,
                tx_index: 3,
                log_index: 7,
                failed_indexed_block_updates: 0,
            }
        );
        assert_eq!(
            after_failed_update,
            SnapshotPoint {
                reorg_epoch: 0,
                block: 100,
                tx_index: 3,
                log_index: 7,
                failed_indexed_block_updates: 1,
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_snapshot_is_loaded_once_per_block() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());

        let first = collect_snapshot_items(&schema, GRAPH_SNAPSHOT_QUERY).await;

        // A channel written without advancing the indexed block stands for any change the
        // database sees while the block is current: subscriptions at that block share one load.
        create_open_channel(conn, 3, 60).await?;
        let same_block = collect_snapshot_items(&schema, GRAPH_SNAPSHOT_QUERY).await;

        init_chain_info(conn, 101, 0, 0).await?;
        let next_block = collect_snapshot_items(&schema, GRAPH_SNAPSHOT_QUERY).await;

        assert_eq!(first.len(), 3);
        assert_eq!(same_block.len(), 3);
        assert_eq!(next_block.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_snapshot_is_loaded_again_after_a_reorganization() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());

        let before_reorg = collect_snapshot_items(&schema, GRAPH_SNAPSHOT_QUERY).await;

        // The indexer is at the same block number again, on a fork with different content
        create_open_channel(conn, 3, 60).await?;
        indexer_state.signal_shutdown();
        let after_reorg = collect_snapshot_items(&schema, GRAPH_SNAPSHOT_QUERY).await;

        assert_eq!(before_reorg.len(), 3);
        assert_eq!(after_reorg.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_shared_snapshot_ends_with_one_cursor() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());
        let query = "subscription { openedChannelGraphUpdated { cursor { block } } }";

        // The second subscription is served from the shared rows
        for _ in 0..2 {
            let items = collect_snapshot_items(&schema, query).await;
            let cursors: Vec<&serde_json::Value> = items
                .iter()
                .map(|item| &item["openedChannelGraphUpdated"]["cursor"])
                .collect();

            assert_eq!(cursors.len(), 3);
            assert!(cursors[0].is_null());
            assert!(cursors[1].is_null());
            assert!(!cursors[2].is_null());
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_account_updated_unfiltered_snapshot_is_loaded_once_per_block() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3u8 {
            create_test_account(conn, vec![index + 1; 20], &format!("peer{index}")).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());

        let first = collect_snapshot_items(&schema, ACCOUNT_SNAPSHOT_QUERY).await;

        create_test_account(conn, vec![9; 20], "peer9").await?;
        let same_block = collect_snapshot_items(&schema, ACCOUNT_SNAPSHOT_QUERY).await;

        init_chain_info(conn, 101, 0, 0).await?;
        let next_block = collect_snapshot_items(&schema, ACCOUNT_SNAPSHOT_QUERY).await;

        assert_eq!(first.len(), 3);
        assert_eq!(same_block.len(), 3);
        assert_eq!(next_block.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn test_account_updated_snapshot_ends_when_a_reorg_is_signaled_while_the_load_waits() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3u8 {
            create_test_account(conn, vec![index + 1; 20], &format!("peer{index}")).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let subscription = tokio::spawn({
            let schema = schema.clone();
            async move {
                let mut stream = schema.execute_stream(ACCOUNT_SNAPSHOT_QUERY).boxed();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    items.push(item);
                }
                items
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        indexer_state.signal_shutdown();
        drop(slot);

        let items = tokio::time::timeout(Duration::from_secs(2), subscription).await??;
        assert!(
            items.is_empty(),
            "a reorg during the account load must end the stream before any account"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_account_updated_snapshot_ends_when_a_reorg_is_signaled_during_emission() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3u8 {
            create_test_account(conn, vec![index + 1; 20], &format!("peer{index}")).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());
        let mut stream = schema.execute_stream(ACCOUNT_SNAPSHOT_QUERY).boxed();

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the first account snapshot row")
            .expect("stream ended before the first account snapshot row");
        first.into_result().expect("first account snapshot row failed");

        indexer_state.signal_shutdown();
        let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("a reorg during account emission must end the stream");
        assert!(next.is_none(), "no account may follow a reorg signal");
        Ok(())
    }

    #[tokio::test]
    async fn test_account_updated_filtered_snapshot_is_not_shared() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_test_account(conn, vec![1; 20], "peer0").await?;
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());

        // Fill the shared snapshot, then add an account it does not hold
        let unfiltered = collect_snapshot_items(&schema, ACCOUNT_SNAPSHOT_QUERY).await;
        let added = create_test_account(conn, vec![9; 20], "peer9").await?;
        let filtered = collect_snapshot_items(
            &schema,
            &format!("subscription {{ accountUpdated(keyid: {added}) {{ keyid }} }}"),
        )
        .await;

        assert_eq!(unfiltered.len(), 1);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0]["accountUpdated"]["keyid"], added);
        Ok(())
    }

    #[tokio::test]
    async fn test_a_burst_of_subscriptions_all_receive_their_snapshot() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        // Far fewer load slots than subscriptions, and a queue timeout a queued load would hit
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_millis(200));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);

        let subscriptions: Vec<_> = (0..50)
            .map(|index| {
                let schema = schema.clone();
                tokio::spawn(async move {
                    let query = if index % 2 == 0 {
                        GRAPH_SNAPSHOT_QUERY
                    } else {
                        ACCOUNT_SNAPSHOT_QUERY
                    };
                    (query, collect_snapshot_items(&schema, query).await.len())
                })
            })
            .collect();

        for subscription in subscriptions {
            let (query, received) = subscription.await?;
            let expected = if query == GRAPH_SNAPSHOT_QUERY { 3 } else { 6 };
            assert_eq!(received, expected, "{query}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_account_updated_ends_when_its_snapshot_load_times_out() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_test_account(conn, vec![1; 20], "peer0").await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_millis(50));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let queries = [
            ACCOUNT_SNAPSHOT_QUERY,
            "subscription { accountUpdated(keyid: 1) { keyid } }",
        ];

        // The only load slot stays taken, so every initial account load hits the queue timeout
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        for query in queries {
            let mut stream = schema.execute_stream(query).boxed();
            let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap_or_else(|_| panic!("{query} should end after its snapshot load timed out"));

            assert!(next.is_none(), "{query} should end without yielding an item");
        }
        drop(slot);
        Ok(())
    }

    #[tokio::test]
    async fn test_snapshot_subscriptions_wait_for_a_free_load_slot() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_millis(50));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let queries = [
            GRAPH_SNAPSHOT_QUERY,
            ACCOUNT_SNAPSHOT_QUERY,
            "subscription { channelUpdated { concreteChannelId } }",
            "subscription { accountUpdated(keyid: 1) { keyid } }",
        ];

        // While the only slot is taken, no subscription gets its snapshot
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        for query in queries {
            if query == GRAPH_SNAPSHOT_QUERY {
                // The graph reports the wait it gave up on instead of ending silently
                let errors = first_graph_response(&schema, query)
                    .await
                    .into_result()
                    .expect_err("the queue timeout must reach the client");
                assert_eq!(
                    error_code(&errors[0]),
                    Some(async_graphql::Value::from(errors::codes::TIMEOUT))
                );
                continue;
            }
            assert_eq!(collect_snapshot_items(&schema, query).await.len(), 0, "{query}");
        }

        // Once it is free again, each of them does
        drop(slot);
        for query in queries {
            assert_ne!(collect_snapshot_items(&schema, query).await.len(), 0, "{query}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_snapshot_ends_when_a_reorg_is_signaled_while_the_load_waits()
    -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let subscription = tokio::spawn({
            let schema = schema.clone();
            async move {
                let mut stream = schema.execute_stream(GRAPH_SNAPSHOT_QUERY).boxed();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    items.push(item);
                }
                items
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        indexer_state.signal_shutdown();
        drop(slot);

        let items = tokio::time::timeout(Duration::from_secs(2), subscription).await??;
        assert!(
            items.is_empty(),
            "a reorg during the load must end the stream before any row"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_snapshot_ends_when_a_reorg_is_signaled_during_emission() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());
        let mut stream = schema.execute_stream(GRAPH_SNAPSHOT_QUERY).boxed();

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the first snapshot row")
            .expect("stream ended before the first snapshot row");
        first.into_result().expect("first snapshot row failed");

        indexer_state.signal_shutdown();
        let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("a reorg during emission must end the stream");
        assert!(next.is_none(), "no row, and no cursor, may follow a reorg signal");
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_resume_ends_when_a_reorg_is_signaled_while_the_load_waits() -> anyhow::Result<()>
    {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let query = r#"subscription { openedChannelGraphUpdated(after: { block: "0", transactionIndex: "0", logIndex: "0" }) { channel { concreteChannelId } } }"#;

        let subscription = tokio::spawn({
            let schema = schema.clone();
            async move {
                let mut stream = schema.execute_stream(query).boxed();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    items.push(item);
                }
                items
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        indexer_state.signal_shutdown();
        drop(slot);

        let items = tokio::time::timeout(Duration::from_secs(2), subscription).await??;
        assert!(
            items.is_empty(),
            "a reorg during the resumed load must end the stream before any row"
        );
        Ok(())
    }

    /// Runs `query` and returns the first response, which is an error when the subscription refuses or fails
    async fn first_graph_response(
        schema: &Schema<DummyQuery, EmptyMutation, SubscriptionRoot>,
        query: &str,
    ) -> async_graphql::Response {
        let mut stream = schema.execute_stream(query).boxed();
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the subscription to respond")
            .expect("subscription ended without an item")
    }

    fn error_code(error: &async_graphql::ServerError) -> Option<async_graphql::Value> {
        error
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.get("code"))
            .cloned()
    }

    const GRAPH_RESUME_QUERY: &str = r#"subscription { openedChannelGraphUpdated(after: { block: "BLOCK", transactionIndex: "0", logIndex: "0" }) { channel { concreteChannelId } } }"#;

    #[tokio::test]
    async fn test_opened_channel_graph_resume_rejects_a_cursor_ahead_of_the_index() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_open_channel(conn, 0, 50).await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);

        let response = first_graph_response(&schema, &GRAPH_RESUME_QUERY.replace("BLOCK", "101")).await;

        let errors = response
            .into_result()
            .expect_err("a cursor ahead of the index must be rejected");
        assert_eq!(
            error_code(&errors[0]),
            Some(async_graphql::Value::from(errors::codes::CURSOR_AHEAD_OF_INDEX))
        );
        assert_eq!(errors[0].message, errors::messages::cursor_ahead_of_index(101, 100));
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_resume_accepts_a_cursor_at_the_watermark_block() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_open_channel(conn, 0, 50).await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);

        let items = collect_snapshot_items(&schema, &GRAPH_RESUME_QUERY.replace("BLOCK", "100")).await;

        assert!(
            items.is_empty(),
            "nothing changed after the cursor, so nothing is replayed"
        );
        Ok(())
    }

    #[rstest::rstest]
    #[case::snapshot("subscription { openedChannelGraphUpdated { channel { concreteChannelId } } }")]
    #[case::resume(GRAPH_RESUME_QUERY)]
    #[tokio::test]
    async fn test_opened_channel_graph_reports_a_snapshot_queue_timeout(#[case] query: &str) -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_open_channel(conn, 0, 50).await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_millis(50));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let response = first_graph_response(&schema, &query.replace("BLOCK", "10")).await;

        let errors = response
            .into_result()
            .expect_err("the queue timeout must reach the client");
        assert_eq!(
            error_code(&errors[0]),
            Some(async_graphql::Value::from(errors::codes::TIMEOUT))
        );
        drop(slot);
        Ok(())
    }

    #[tokio::test]
    async fn test_opened_channel_graph_reports_event_bus_lag() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        let indexer_state = IndexerState::new(1, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);

        let mut stream = schema
            .execute_stream("subscription { openedChannelGraphUpdated { channel { concreteChannelId } } }")
            .boxed();
        // The empty snapshot ends and the stream waits for live events; the receiver exists from here on.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), stream.next())
                .await
                .is_err()
        );
        for _ in 0..3 {
            indexer_state.publish_event(IndexerEvent::SafeDeployed(Address::default()));
        }

        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the lag error")
            .expect("the stream ended without a reason");
        let errors = response
            .into_result()
            .expect_err("a lagging bus must end the stream with an error");
        assert_eq!(
            error_code(&errors[0]),
            Some(async_graphql::Value::from(errors::codes::SUBSCRIPTION_LAGGED))
        );
        Ok(())
    }

    /// A resume after a reorganization must deliver the corrective state. It does not today: the corrective state
    /// sits at `(canonical_block, 0, 0)`, below the pre-reorg cursor, and resumes select states strictly after it.
    #[tokio::test]
    #[ignore = "known gap: corrective states of a reorg sit below a pre-reorg cursor and are skipped"]
    async fn test_opened_channel_graph_resume_after_a_reorg_delivers_the_corrective_state() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 160, 0, 0).await?;
        let src = create_test_account(conn, vec![1; 20], "src").await?;
        let dst = create_test_account(conn, vec![2; 20], "dst").await?;
        let channel = create_test_channel(conn, src, dst, "ch00").await?;
        // Valid state, orphaned state the client already saw at block 150, corrective state at the canonical block
        insert_channel_state(conn, channel, 110, 0, 0, vec![0; 12], 1).await?;
        insert_channel_state(conn, channel, 150, 0, 1, vec![1; 12], 1).await?;
        insert_channel_state(conn, channel, 120, 0, 0, vec![0; 12], 1).await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let query = r#"subscription { openedChannelGraphUpdated(after: { block: "150", transactionIndex: "0", logIndex: "1" }) { channel { concreteChannelId } } }"#;

        let items = collect_snapshot_items(&schema, query).await;

        assert_eq!(
            items.len(),
            1,
            "the corrective state must reach a client resuming from a pre-reorg cursor"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_channel_updated_snapshot_ends_when_a_reorg_is_signaled_while_the_load_waits() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let subscription = tokio::spawn({
            let schema = schema.clone();
            async move {
                let mut stream = schema.execute_stream(CHANNEL_SNAPSHOT_QUERY).boxed();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    items.push(item);
                }
                items
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        indexer_state.signal_shutdown();
        drop(slot);

        let items = tokio::time::timeout(Duration::from_secs(2), subscription).await??;
        assert!(
            items.is_empty(),
            "a reorg during the channel load must end the stream before any channel"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_channel_updated_snapshot_ends_when_a_reorg_is_signaled_during_emission() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_open_channel(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());
        let mut stream = schema.execute_stream(CHANNEL_SNAPSHOT_QUERY).boxed();

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the first channel snapshot row")
            .expect("stream ended before the first channel snapshot row");
        first.into_result().expect("first channel snapshot row failed");

        indexer_state.signal_shutdown();
        let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("a reorg during channel emission must end the stream");
        assert!(next.is_none(), "no channel may follow a reorg signal");
        Ok(())
    }

    #[tokio::test]
    async fn test_service_updated_snapshot_ends_when_a_reorg_is_signaled_while_the_load_waits() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_service_entry(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_secs(5));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let subscription = tokio::spawn({
            let schema = schema.clone();
            async move {
                let mut stream = schema.execute_stream(SERVICE_SNAPSHOT_QUERY).boxed();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    items.push(item);
                }
                items
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        indexer_state.signal_shutdown();
        drop(slot);

        let items = tokio::time::timeout(Duration::from_secs(2), subscription).await??;
        assert!(
            items.is_empty(),
            "a reorg during the service entry load must end the stream before any entry"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_service_updated_snapshot_ends_when_a_reorg_is_signaled_during_emission() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        for index in 0..3 {
            create_service_entry(conn, index, 50).await?;
        }
        let indexer_state = IndexerState::new(10, 100);
        let schema = snapshot_test_schema(conn, &indexer_state, &SubscriptionSnapshots::default());
        let mut stream = schema.execute_stream(SERVICE_SNAPSHOT_QUERY).boxed();

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the first service entry snapshot row")
            .expect("stream ended before the first service entry snapshot row");
        first.into_result().expect("first service entry snapshot row failed");

        indexer_state.signal_shutdown();
        let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("a reorg during service entry emission must end the stream");
        assert!(next.is_none(), "no service entry may follow a reorg signal");
        Ok(())
    }

    #[tokio::test]
    async fn test_curvy_history_reports_the_snapshot_queue_timeout() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_curvy_pending_note(conn, 1, 50).await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_millis(50));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let slot = snapshots
            .limiter
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let mut stream = schema
            .execute_stream("subscription { curvyPendingNote { noteId } }")
            .boxed();
        let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the Curvy history to report its queue timeout")
            .expect("Curvy history ended without an item");
        let errors = response
            .into_result()
            .expect_err("Curvy history must yield the queue timeout instead of rows");
        assert_eq!(
            errors[0].message,
            errors::messages::snapshot_queue_timed_out(Duration::from_millis(50))
        );
        drop(slot);
        Ok(())
    }

    #[tokio::test]
    async fn test_curvy_history_pages_without_repeating_or_skipping_rows() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        let expected = [
            (1u8, 50i64, 0i64, 0i64, 0i64),
            (2, 50, 0, 0, 1),
            (3, 50, 0, 1, 0),
            (4, 50, 1, 0, 0),
            (5, 51, 0, 0, 0),
        ];
        for &(index, block, tx_index, log_index, event_item_index) in &expected {
            create_curvy_pending_note_at(conn, index, block, tx_index, log_index, event_item_index).await?;
        }
        let snapshots = SubscriptionSnapshots::default();
        let history = curvy_history_stream(
            snapshots.limiter.clone(),
            conn.clone(),
            curvy_pending_note::Entity::find()
                .order_by_asc(curvy_pending_note::Column::PublishedBlock)
                .order_by_asc(curvy_pending_note::Column::PublishedTxIndex)
                .order_by_asc(curvy_pending_note::Column::PublishedLogIndex)
                .order_by_asc(curvy_pending_note::Column::EventItemIndex),
            CurvyHistoryPosition {
                columns: curvy_pending_note::Entity::POSITION,
                of: |row| {
                    [
                        row.published_block,
                        row.published_tx_index,
                        row.published_log_index,
                        row.event_item_index,
                    ]
                },
            },
            2,
            "fetch Curvy pending-note history",
            Ok::<_, QueryFailedError>,
        );
        pin_mut!(history);

        let mut positions = Vec::new();
        while let Some(row) = history.next().await {
            let row = row.map_err(|error| anyhow::anyhow!(error.message))?;
            positions.push((
                row.published_block,
                row.published_tx_index,
                row.published_log_index,
                row.event_item_index,
            ));
        }

        let expected = expected
            .into_iter()
            .map(|(_, block, tx_index, log_index, event_item_index)| (block, tx_index, log_index, event_item_index))
            .collect::<Vec<_>>();
        assert_eq!(positions, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_curvy_history_releases_its_snapshot_permit_before_yielding() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let conn = db.conn(blokli_db::TargetDb::Index);
        init_chain_info(conn, 100, 0, 0).await?;
        create_curvy_pending_note(conn, 1, 50).await?;
        create_curvy_pending_note(conn, 2, 60).await?;
        let indexer_state = IndexerState::new(10, 100);
        let snapshots = SubscriptionSnapshots::new(1, Duration::from_millis(50));
        let schema = snapshot_test_schema(conn, &indexer_state, &snapshots);
        let mut stream = schema
            .execute_stream("subscription { curvyPendingNote { noteId } }")
            .boxed();

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timeout waiting for the first Curvy history row")
            .expect("Curvy history ended before its first row");
        first.into_result().expect("first Curvy history row failed");

        let permit = tokio::time::timeout(Duration::from_millis(200), snapshots.limiter.acquire())
            .await
            .expect("a yielded Curvy history row must not keep its snapshot permit")
            .expect("the snapshot permit must be free while the client reads");
        drop(permit);
        Ok(())
    }
}
