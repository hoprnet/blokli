use blokli_api_types::{Account, Channel, ChannelStatePosition, ChannelUpdate, TokenValueString, UInt64};
use blokli_db::errors::DbSqlError;
use blokli_db_entity::{account, conversions::account_aggregation};
use chrono::{DateTime, Utc};
use hopr_bindings::exports::alloy::hex;
#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::telemetry::SimpleCounter;
use hopr_types::{
    internal::channels::{ChannelBuilder, ChannelEntry, ChannelStatus},
    primitive::prelude::{Address, ToHex},
};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use tracing::error;

use crate::errors::{CoreEthereumIndexerError, Result};

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_INDEXER_CHANNEL_UPDATE_FAILURES: Option<SimpleCounter> =
        SimpleCounter::new(
            "blokli_indexer_channel_update_failures_total",
            "Channel updates that could not be built after the channel state was written, rolling the log back",
        ).inspect_err(|error| error!(%error, metric = "blokli_indexer_channel_update_failures_total", "failed to register telemetry metric")).ok();
}

/// Counts a channel update that could not be built after the channel state was written.
///
/// Without telemetry, or when the metric is not registered, the function does nothing.
fn record_channel_update_failure() {
    #[cfg(all(feature = "telemetry", not(test)))]
    if let Some(metric) = METRIC_INDEXER_CHANNEL_UPDATE_FAILURES.as_ref() {
        metric.increment();
    }
}

/// Builds the `ChannelUpdate` to publish for a channel state that has just been written.
///
/// The channel and its position come from the state the handler wrote, so the update never depends on reading that
/// state back. Only the two accounts are read, using the same transaction. The state write creates both accounts,
/// so a failure here means the database read itself failed.
///
/// # Errors
/// Returns an error when an account cannot be read or the state values do not fit the API types. A failed account
/// read is a `DbApiError`, never a `ProcessError`: the block loop skips a log whose replay fails with a
/// `ProcessError` and moves on, which would lose the state change, whereas a database error makes it panic so the
/// log is replayed after a restart. The failure is
/// counted in `blokli_indexer_channel_update_failures_total`. The caller must return it, so that the transaction
/// that wrote the state is rolled back instead of being committed without its event.
pub(super) async fn build_channel_update<C>(
    conn: &C,
    channel: &ChannelEntry,
    block: u32,
    tx_index: u32,
    log_index: u32,
) -> Result<ChannelUpdate>
where
    C: ConnectionTrait,
{
    build_channel_update_inner(conn, channel, block, tx_index, log_index)
        .await
        .inspect_err(|error| {
            record_channel_update_failure();
            error!(channel_id = %channel.get_id(), %error, "failed to build the channel update for a written channel state");
        })
}

async fn build_channel_update_inner<C>(
    conn: &C,
    channel: &ChannelEntry,
    block: u32,
    tx_index: u32,
    log_index: u32,
) -> Result<ChannelUpdate>
where
    C: ConnectionTrait,
{
    let source = read_account_update(conn, &channel.source).await?;
    let destination = read_account_update(conn, &channel.destination).await?;

    let closure_time = match channel.status {
        ChannelStatus::PendingToClose(time) => Some(DateTime::<Utc>::from(time)),
        _ => None,
    };

    let channel_gql = Channel {
        concrete_channel_id: hex::encode(channel.get_id().as_ref()),
        source: source.keyid,
        destination: destination.keyid,
        balance: TokenValueString(channel.balance.to_string()),
        status: i16::from(i8::from(channel.status)).into(),
        epoch: i32::try_from(channel.channel_epoch).map_err(|e| {
            CoreEthereumIndexerError::ValidationError(format!(
                "Channel epoch {} out of range for i32: {}",
                channel.channel_epoch, e
            ))
        })?,
        ticket_index: UInt64(channel.ticket_index),
        closure_time,
    };

    Ok(ChannelUpdate {
        channel: channel_gql,
        source,
        destination,
        position: Some(ChannelStatePosition {
            block: UInt64(u64::from(block)),
            transaction_index: UInt64(u64::from(tx_index)),
            log_index: UInt64(u64::from(log_index)),
        }),
    })
}

/// Helper function to construct a complete Account from database account address
///
/// This function queries the database for the account with all related data
/// (balances, announcements, safe address) and constructs a complete Account GraphQL object.
/// This is used to create events to publish to subscribers.
///
/// # Arguments
/// * `db` - Database connection
/// * `address` - The on-chain account address
///
/// # Returns
/// * `Result<Account>` - Complete account with all data
///
/// # Errors
/// * Returns error if account not found
pub(super) async fn construct_account_update<C>(conn: &C, address: &Address) -> Result<Account>
where
    C: ConnectionTrait,
{
    read_account_update(conn, address)
        .await
        .map_err(|error| CoreEthereumIndexerError::ProcessError(error.to_string()))
}

/// Reads a complete `Account` and reports a failure as the database error it is.
async fn read_account_update<C>(conn: &C, address: &Address) -> Result<Account>
where
    C: ConnectionTrait,
{
    let account = account::Entity::find()
        .filter(account::Column::ChainKey.eq(address.as_ref().to_vec()))
        .one(conn)
        .await
        .map_err(DbSqlError::from)?
        .ok_or_else(|| DbSqlError::EntityNotFound(format!("account {}", address.to_hex())))?;

    let aggregated = account_aggregation::fetch_accounts_by_keyids(conn, vec![account.id])
        .await
        .map_err(DbSqlError::from)?
        .into_iter()
        .next()
        .ok_or_else(|| DbSqlError::EntityNotFound(format!("account data {}", account.id)))?;

    Ok(Account {
        keyid: aggregated.keyid,
        chain_key: aggregated.chain_key,
        packet_key: aggregated.packet_key,
        safe_address: aggregated.safe_address,
        multi_addresses: aggregated.multi_addresses,
    })
}

pub(super) fn build_channel_entry(
    source: Address,
    destination: Address,
    balance: hopr_types::primitive::prelude::HoprBalance,
    ticket_index: u64,
    status: ChannelStatus,
    channel_epoch: u32,
) -> Result<ChannelEntry> {
    ChannelBuilder::default()
        .between(source, destination)
        .balance(balance)
        .ticket_index(ticket_index)
        .status(status)
        .epoch(channel_epoch)
        .build()
        .map_err(|error| CoreEthereumIndexerError::ProcessError(format!("invalid channel entry: {error}")))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use blokli_db::{BlokliDbGeneralModelOperations, channels::BlokliDbChannelOperations, db::BlokliDb};
    use hopr_types::primitive::prelude::HoprBalance;

    use super::*;
    use crate::{errors::CoreEthereumIndexerError, handlers::test_utils::test_helpers::*};

    fn entry(status: ChannelStatus) -> anyhow::Result<ChannelEntry> {
        Ok(build_channel_entry(
            *SELF_CHAIN_ADDRESS,
            *COUNTERPARTY_CHAIN_ADDRESS,
            HoprBalance::from(7u64),
            3,
            status,
            2,
        )?)
    }

    /// The update is built from the written state and the account rows, and does not read the channel back.
    #[tokio::test]
    async fn test_build_channel_update_uses_written_state() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        create_test_accounts(&db).await?;

        let closure_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let channel = entry(ChannelStatus::PendingToClose(closure_time))?;

        // The channel is deliberately never stored: the update must not depend on reading it back.
        let update = db
            .begin_transaction()
            .await?
            .perform(|tx| Box::pin(async move { build_channel_update(tx.as_ref(), &channel, 10, 4, 5).await }))
            .await?;

        assert_eq!(update.channel.epoch, 2);
        assert_eq!(update.channel.ticket_index, UInt64(3));
        assert_eq!(update.channel.status, blokli_api_types::ChannelStatus::PendingToClose);
        assert_eq!(update.channel.closure_time, Some(DateTime::<Utc>::from(closure_time)));
        assert_eq!(update.channel.source, update.source.keyid);
        assert_eq!(update.channel.destination, update.destination.keyid);
        let position = update.position.expect("position is set");
        assert_eq!(
            (position.block, position.transaction_index, position.log_index),
            (UInt64(10), UInt64(4), UInt64(5))
        );
        Ok(())
    }

    /// When the update cannot be built, the error reaches the caller, so the transaction that wrote the state rolls
    /// back instead of committing a change without its event.
    #[tokio::test]
    async fn test_failed_channel_update_rolls_back_the_written_state() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let channel = entry(ChannelStatus::Open)?;
        let channel_id = *channel.get_id();

        let result = db
            .begin_transaction()
            .await?
            .perform(|tx| {
                let db = db.clone();
                Box::pin(async move {
                    db.upsert_channel(tx.into(), channel, 10, 0, 0).await?;
                    // The update is requested for a channel whose accounts are unknown, which makes the build fail.
                    let unknown = build_channel_entry(
                        *SELF_CHAIN_ADDRESS,
                        Address::from([9u8; 20]),
                        HoprBalance::from(7u64),
                        3,
                        ChannelStatus::Open,
                        2,
                    )?;
                    build_channel_update(tx.as_ref(), &unknown, 10, 0, 0).await?;
                    Ok::<_, CoreEthereumIndexerError>(())
                })
            })
            .await;

        assert!(matches!(result, Err(CoreEthereumIndexerError::DbApiError(_))));
        assert!(db.get_channel_by_id(None, &channel_id).await?.is_none());
        Ok(())
    }
}
