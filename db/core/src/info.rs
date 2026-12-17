use async_trait::async_trait;
use blokli_db_entity::{chain_info, prelude::ChainInfo};
use futures::TryFutureExt;
use hopr_types::{
    crypto::prelude::Hash,
    internal::prelude::WinningProbability,
    primitive::prelude::{HoprBalance, IntoEndian},
};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
use tracing::trace;

use crate::{
    BlokliDbGeneralModelOperations, OptTx, SINGULAR_TABLE_FIXED_ID, TargetDb,
    api::info::{DomainSeparator, IndexerData},
    db::BlokliDb,
    errors::{DbSqlError, DbSqlError::MissingFixedTableEntry, Result},
    index_tables::{all_index_tables_empty, delete_all_index_rows, insert_missing_singletons},
    numeric::{i64_to_u32, i64_to_u64, u64_to_i64},
};

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexerStateInfo {
    // the latest block number that has been indexed and persisted to the database
    pub latest_block_number: u32,
    pub latest_log_block_number: u32,
    pub latest_log_checksum: Hash,
}

/// Defines DB access API for various node information.
///
/// # Checksum computation
///
/// $H$ denotes Keccak256 hash function and $||$  byte string concatenation.
///
/// For a block $b_1$ containing logs $L_1, L_2, \ldots L_n$ corresponding to tx hashes $Tx_1, Tx_2, \ldots Tx_n$, a
/// block hash is computed as:
///
/// ```math
/// H_{b_1} = H(Tx_1 || Tx_2 || \ldots || Tx_n)
/// ```
/// Given $C_0 = H(0x00...0)$ , the checksum $C_{k+1}$ after processing block $b_{k+1}$ is given as follows:
///
/// ```math
/// C_{k+1} = H(C_k || H_{b_{k+1}})
/// ```
#[async_trait]
pub trait BlokliDbInfoOperations {
    /// Checks if the index is empty.
    ///
    /// # Returns
    ///
    /// A `Result` containing a boolean indicating whether the index is empty.
    async fn index_is_empty(&self) -> Result<bool>;

    /// Removes all data from all tables in the index database.
    ///
    /// # Returns
    ///
    /// A `Result` indicating the success or failure of the operation.
    async fn clear_index_db<'a>(&'a self, tx: OptTx<'a>) -> Result<()>;

    /// Gets stored Indexer data.
    ///
    /// To update information stored in [IndexerData], use the individual setter methods,
    /// such as [`BlokliDbInfoOperations::set_domain_separator`]... etc.
    async fn get_indexer_data<'a>(&'a self, tx: OptTx<'a>) -> Result<IndexerData>;

    /// Sets a domain separator.
    ///
    /// To retrieve stored domain separator info, use [`BlokliDbInfoOperations::get_indexer_data`],
    async fn set_domain_separator<'a>(&'a self, tx: OptTx<'a>, dst_type: DomainSeparator, value: Hash) -> Result<()>;

    /// Sets the minimum required winning probability for incoming tickets.
    /// The value must be between zero and 1.
    async fn set_minimum_incoming_ticket_win_prob<'a>(
        &'a self,
        tx: OptTx<'a>,
        win_prob: WinningProbability,
    ) -> Result<()>;

    /// Updates the ticket price.
    /// To retrieve the stored ticket price, use [`BlokliDbInfoOperations::get_indexer_data`],
    async fn update_ticket_price<'a>(&'a self, tx: OptTx<'a>, price: HoprBalance) -> Result<()>;

    /// Updates the key binding fee.
    /// To retrieve the stored key binding fee, use [`BlokliDbInfoOperations::get_indexer_data`],
    async fn update_key_binding_fee<'a>(&'a self, tx: OptTx<'a>, fee: HoprBalance) -> Result<()>;

    /// Sets the channel closure grace period in seconds.
    /// To retrieve the stored grace period, use [`BlokliDbInfoOperations::get_indexer_data`],
    async fn set_channel_closure_grace_period<'a>(&'a self, tx: OptTx<'a>, period_seconds: u64) -> Result<()>;

    /// Gets the indexer state info.
    async fn get_indexer_state_info<'a>(&'a self, tx: OptTx<'a>) -> Result<IndexerStateInfo>;

    /// Updates the indexer state info.
    async fn set_indexer_state_info<'a>(&'a self, tx: OptTx<'a>, block_num: u32) -> Result<()>;

    /// Gets the first block of a failed verification range, if the index is halted.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails, if the `chain_info` row is missing, or if the
    /// stored block is negative.
    async fn verification_failed_at(&self) -> Result<Option<u64>>;

    /// Records or clears an unresolved verification mismatch.
    ///
    /// `Some(block)` records the first block of the failed range. `None` clears the marker.
    ///
    /// # Errors
    ///
    /// Returns an error if the block does not fit in an `i64`, or if the update fails.
    async fn set_verification_failed_at(&self, block: Option<u64>) -> Result<()>;
}

#[async_trait]
impl BlokliDbInfoOperations for BlokliDb {
    async fn verification_failed_at(&self) -> Result<Option<u64>> {
        chain_info::Entity::find_by_id(SINGULAR_TABLE_FIXED_ID)
            .one(self.conn(TargetDb::Index))
            .await?
            .ok_or_else(|| MissingFixedTableEntry("chain_info".into()))?
            .verification_failed_at
            .map(|block| i64_to_u64(block, "verification_failed_at"))
            .transpose()
    }

    async fn set_verification_failed_at(&self, block: Option<u64>) -> Result<()> {
        chain_info::ActiveModel {
            id: Set(SINGULAR_TABLE_FIXED_ID),
            verification_failed_at: Set(block.map(|n| u64_to_i64(n, "verification_failed_at")).transpose()?),
            ..Default::default()
        }
        .update(self.conn(TargetDb::Index))
        .await?;
        Ok(())
    }

    async fn index_is_empty(&self) -> Result<bool> {
        all_index_tables_empty(self.conn(TargetDb::Index)).await
    }

    async fn clear_index_db<'a>(&'a self, tx: OptTx<'a>) -> Result<()> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    delete_all_index_rows(tx.as_ref()).await?;
                    ChainInfo::delete_many().exec(tx.as_ref()).await?;

                    // The indexer keeps running after this wipe and needs both singleton rows.
                    insert_missing_singletons(tx.as_ref()).await?;

                    Ok::<(), DbSqlError>(())
                })
            })
            .await?;

        Ok(())
    }

    async fn get_indexer_data<'a>(&'a self, tx: OptTx<'a>) -> Result<IndexerData> {
        let myself = self.clone();
        Ok(myself
            .nest_transaction(tx)
            .and_then(|op| {
                op.perform(|tx| {
                    Box::pin(async move {
                        let model = chain_info::Entity::find_by_id(SINGULAR_TABLE_FIXED_ID)
                            .one(tx.as_ref())
                            .await?
                            .ok_or(MissingFixedTableEntry("chain_info".into()))?;

                        let ledger_dst = if let Some(b) = model.ledger_dst {
                            let bytes: &[u8] = b.as_ref();
                            Some(Hash::try_from(bytes)?)
                        } else {
                            None
                        };

                        let safe_registry_dst = if let Some(b) = model.safe_registry_dst {
                            let bytes: &[u8] = b.as_ref();
                            Some(Hash::try_from(bytes)?)
                        } else {
                            None
                        };

                        let channels_dst = if let Some(b) = model.channels_dst {
                            let bytes: &[u8] = b.as_ref();
                            Some(Hash::try_from(bytes)?)
                        } else {
                            None
                        };

                        Ok::<_, DbSqlError>(IndexerData {
                            ledger_dst,
                            safe_registry_dst,
                            channels_dst,
                            ticket_price: model.ticket_price.map(HoprBalance::from_be_bytes),
                            key_binding_fee: model.key_binding_fee.map(HoprBalance::from_be_bytes),
                            minimum_incoming_ticket_winning_prob: model.min_incoming_ticket_win_prob.try_into()?,
                            channel_closure_grace_period: model
                                .channel_closure_grace_period
                                .and_then(|p| u64::try_from(p).ok()),
                        })
                    })
                })
            })
            .await?)
    }

    async fn set_domain_separator<'a>(&'a self, tx: OptTx<'a>, dst_type: DomainSeparator, value: Hash) -> Result<()> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    let mut active_model = chain_info::ActiveModel {
                        id: Set(SINGULAR_TABLE_FIXED_ID),
                        ..Default::default()
                    };

                    match dst_type {
                        DomainSeparator::Ledger => {
                            active_model.ledger_dst = Set(Some(value.as_ref().into()));
                        }
                        DomainSeparator::SafeRegistry => {
                            active_model.safe_registry_dst = Set(Some(value.as_ref().into()));
                        }
                        DomainSeparator::Channel => {
                            active_model.channels_dst = Set(Some(value.as_ref().into()));
                        }
                    }

                    // DB is primed in the migration, so only update is needed
                    active_model.update(tx.as_ref()).await?;

                    Ok::<(), DbSqlError>(())
                })
            })
            .await?;

        Ok(())
    }

    async fn set_minimum_incoming_ticket_win_prob<'a>(
        &'a self,
        tx: OptTx<'a>,
        win_prob: WinningProbability,
    ) -> Result<()> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    chain_info::ActiveModel {
                        id: Set(SINGULAR_TABLE_FIXED_ID),
                        min_incoming_ticket_win_prob: Set(win_prob.as_f64()),
                        ..Default::default()
                    }
                    .update(tx.as_ref())
                    .await?;

                    Ok::<(), DbSqlError>(())
                })
            })
            .await?;

        Ok(())
    }

    async fn update_ticket_price<'a>(&'a self, tx: OptTx<'a>, price: HoprBalance) -> Result<()> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    chain_info::ActiveModel {
                        id: Set(SINGULAR_TABLE_FIXED_ID),
                        ticket_price: Set(Some(price.to_be_bytes().into())),
                        ..Default::default()
                    }
                    .update(tx.as_ref())
                    .await?;

                    Ok::<(), DbSqlError>(())
                })
            })
            .await?;

        Ok(())
    }

    async fn update_key_binding_fee<'a>(&'a self, tx: OptTx<'a>, fee: HoprBalance) -> Result<()> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    chain_info::ActiveModel {
                        id: Set(SINGULAR_TABLE_FIXED_ID),
                        key_binding_fee: Set(Some(fee.to_be_bytes().into())),
                        ..Default::default()
                    }
                    .update(tx.as_ref())
                    .await?;

                    Ok::<(), DbSqlError>(())
                })
            })
            .await?;

        Ok(())
    }

    async fn set_channel_closure_grace_period<'a>(&'a self, tx: OptTx<'a>, period_seconds: u64) -> Result<()> {
        let period_i64 = i64::try_from(period_seconds).map_err(|_| {
            DbSqlError::InvalidData(format!(
                "channel_closure_grace_period {} exceeds i64::MAX",
                period_seconds
            ))
        })?;

        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    chain_info::ActiveModel {
                        id: Set(SINGULAR_TABLE_FIXED_ID),
                        channel_closure_grace_period: Set(Some(period_i64)),
                        ..Default::default()
                    }
                    .update(tx.as_ref())
                    .await?;

                    Ok::<(), DbSqlError>(())
                })
            })
            .await?;

        Ok(())
    }

    async fn get_indexer_state_info<'a>(&'a self, tx: OptTx<'a>) -> Result<IndexerStateInfo> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    chain_info::Entity::find_by_id(SINGULAR_TABLE_FIXED_ID)
                        .one(tx.as_ref())
                        .await?
                        .ok_or(DbSqlError::MissingFixedTableEntry("chain_info".into()))
                        .and_then(|m| {
                            let block_number = i64_to_u32(m.last_indexed_block, "last_indexed_block")?;
                            Ok(IndexerStateInfo {
                                latest_block_number: block_number,
                                ..Default::default()
                            })
                        })
                })
            })
            .await
    }

    async fn set_indexer_state_info<'a>(&'a self, tx: OptTx<'a>, block_num: u32) -> Result<()> {
        self.nest_transaction(tx)
            .await?
            .perform(|tx| {
                Box::pin(async move {
                    let model = chain_info::Entity::find_by_id(SINGULAR_TABLE_FIXED_ID)
                        .one(tx.as_ref())
                        .await?
                        .ok_or(MissingFixedTableEntry("chain_info".into()))?;

                    let current_last_indexed_block = i64_to_u32(model.last_indexed_block, "last_indexed_block")?;

                    let mut active_model = model.into_active_model();

                    trace!(
                        old_block = current_last_indexed_block,
                        new_block = block_num,
                        "update block"
                    );

                    active_model.last_indexed_block = Set(i64::from(block_num));
                    active_model.update(tx.as_ref()).await?;

                    Ok::<_, DbSqlError>(())
                })
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use blokli_db_entity::{
        curvy_committed_note, curvy_committed_nullifier, curvy_pending_note, curvy_shard_root, curvy_sync_checkpoint,
        hopr_balance, native_balance,
        prelude::{
            Account, Announcement, Channel, ChannelState, CurvyCommittedNote, CurvyCommittedNullifier,
            CurvyPendingNote, CurvyShardRoot, CurvySyncCheckpoint, HoprBalance as HoprBalanceEntity,
            HoprNodeSafeRegistration, HoprSafeContract, HoprSafeContractState, HoprSafeOwnerState,
            HoprSafeRedeemedStats, HoprSafeThresholdState, NativeBalance, ServiceEntry, ServiceEntryState,
            ServiceRegistryConfig, ServiceType as ServiceTypeEntity, ServiceTypeState,
        },
        service_entry, service_entry_state, service_type, service_type_state,
    };
    use hex_literal::hex;
    use hopr_types::{
        crypto::prelude::{Keypair, OffchainKeypair},
        internal::channels::{ChannelEntry, ChannelStatus},
        primitive::{balance::HoprBalance, prelude::Address},
    };
    use multiaddr::Multiaddr;
    use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};

    use crate::{
        BlokliDbGeneralModelOperations, TargetDb, accounts::BlokliDbAccountOperations,
        channels::BlokliDbChannelOperations, db::BlokliDb, info::BlokliDbInfoOperations,
        node_safe_registrations::BlokliDbNodeSafeRegistrationOperations,
        safe_contracts::BlokliDbSafeContractOperations, safe_history::BlokliDbSafeHistoryOperations,
        safe_redeemed_stats::BlokliDbSafeRedeemedStatsOperations, services::BlokliDbServiceOperations,
    };

    lazy_static::lazy_static! {
        static ref ADDR_1: Address = Address::from(hex!("86fa27add61fafc955e2da17329bba9f31692fe7"));
        static ref ADDR_2: Address = Address::from(hex!("4c8bbd047c2130e702badb23b6b97a88b6562324"));
    }

    #[tokio::test]
    async fn test_set_get_indexer_data() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        let data = db.get_indexer_data(None).await?;
        assert_eq!(data.ticket_price, None);

        let price = HoprBalance::from(10);
        db.update_ticket_price(None, price).await?;

        db.set_minimum_incoming_ticket_win_prob(None, 0.00005.try_into()?)
            .await?;

        let data = db.get_indexer_data(None).await?;

        assert_eq!(data.ticket_price, Some(price));
        assert_eq!(data.minimum_incoming_ticket_winning_prob, 0.00005);
        Ok(())
    }

    #[tokio::test]
    async fn test_set_get_channel_closure_grace_period() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        let data = db.get_indexer_data(None).await?;
        assert_eq!(data.channel_closure_grace_period, None);

        let grace_period = 86400u64; // 24 hours in seconds
        db.set_channel_closure_grace_period(None, grace_period).await?;

        let data = db.get_indexer_data(None).await?;
        assert_eq!(data.channel_closure_grace_period, Some(grace_period));

        Ok(())
    }

    #[tokio::test]
    async fn test_update_key_binding_fee() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        let data = db.get_indexer_data(None).await?;
        assert_eq!(data.key_binding_fee, None);

        let fee = HoprBalance::from(50);
        db.update_key_binding_fee(None, fee).await?;

        let data = db.get_indexer_data(None).await?;
        assert_eq!(data.key_binding_fee, Some(fee));

        Ok(())
    }

    #[tokio::test]
    async fn test_clear_index_db_clears_safe_owner_state() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        db.create_safe_contract(None, *ADDR_1, *ADDR_2, *ADDR_2, 100, 0, 0)
            .await?;
        db.apply_safe_owner_snapshot(None, *ADDR_1, vec![*ADDR_2], "1".into(), 150)
            .await?;
        assert_eq!(db.get_safe_owners(None, *ADDR_1).await?, vec![*ADDR_2]);

        db.clear_index_db(None).await?;

        assert!(db.get_safe_owners(None, *ADDR_1).await?.is_empty());
        assert_eq!(db.get_safe_threshold(None, *ADDR_1).await?, None);
        assert_eq!(
            db.get_safe_owners_synced_block(None, *ADDR_1).await?,
            None,
            "the snapshot marker is reset together with the owner state"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_verification_failed_at_lifecycle() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        assert_eq!(db.verification_failed_at().await?, None);

        db.set_verification_failed_at(Some(42)).await?;
        assert_eq!(db.verification_failed_at().await?, Some(42));

        db.clear_index_db(None).await?;
        assert_eq!(db.verification_failed_at().await?, None);

        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("index.db").display());
        let persistent = BlokliDb::new(&url, None, Default::default()).await?;
        persistent.ensure_singletons().await?;
        persistent.set_verification_failed_at(Some(7)).await?;
        drop(persistent);

        let reopened = BlokliDb::new(&url, None, Default::default()).await?;
        assert_eq!(reopened.verification_failed_at().await?, Some(7));
        Ok(())
    }

    #[tokio::test]
    async fn test_clear_index_db_multiple_times() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;

        // First clear should work
        db.clear_index_db(None).await?;

        // Set some data
        let price = HoprBalance::from(10);
        db.update_ticket_price(None, price).await?;

        // Second clear should work and preserve singleton behavior for ChainInfo
        db.clear_index_db(None).await?;

        // Should be able to get indexer data after second clear (singleton row exists)
        let data = db.get_indexer_data(None).await?;
        assert_eq!(
            data.ticket_price, None,
            "ticket price must be reset to None after clear"
        );

        // Set more data
        let new_price = HoprBalance::from(20);
        db.update_ticket_price(None, new_price).await?;

        // Third clear should work
        db.clear_index_db(None).await?;

        // Should still be able to operate (singleton pattern preserved for ChainInfo)
        let data = db.get_indexer_data(None).await?;
        assert_eq!(
            data.ticket_price, None,
            "ticket price must be reset to None after third clear"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_clear_index_db_wipes_every_index_table() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let c = db.conn(TargetDb::Index);
        assert!(db.index_is_empty().await?);

        db.upsert_account(None, 1, *ADDR_1, *OffchainKeypair::random().public(), None, 10, 0, 0)
            .await?;
        db.upsert_account(None, 2, *ADDR_2, *OffchainKeypair::random().public(), None, 10, 0, 1)
            .await?;
        let maddr: Multiaddr = "/ip4/1.2.3.4/tcp/8000".parse()?;
        db.insert_announcement(None, *ADDR_1, maddr, 11).await?;
        let channel = ChannelEntry::builder()
            .between(*ADDR_1, *ADDR_2)
            .balance(HoprBalance::from(1000u32))
            .ticket_index(1u64)
            .status(ChannelStatus::Open)
            .epoch(1u32)
            .build()?;
        db.upsert_channel(None, channel, 12, 0, 0).await?;
        db.create_safe_contract(None, *ADDR_1, *ADDR_2, *ADDR_2, 100, 0, 0)
            .await?;
        db.apply_safe_owner_snapshot(None, *ADDR_1, vec![*ADDR_2], "1".into(), 150)
            .await?;
        db.record_safe_ticket_redeemed(None, *ADDR_1, *ADDR_2, HoprBalance::from(5), 120, 0, 0)
            .await?;
        db.register_node_to_safe(None, *ADDR_1, *ADDR_2, 120, 0, 1).await?;

        hopr_balance::ActiveModel {
            address: Set(vec![0x11; 20]),
            balance: Set(vec![0; 12]),
            last_changed_block: Set(1),
            last_changed_tx_index: Set(0),
            last_changed_log_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;
        native_balance::ActiveModel {
            address: Set(vec![0x11; 20]),
            balance: Set(vec![0; 12]),
            last_changed_block: Set(1),
            last_changed_tx_index: Set(0),
            last_changed_log_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;

        curvy_pending_note::ActiveModel {
            note_id: Set(vec![1; 32]),
            ephemeral_key_x: Set(vec![2; 32]),
            ephemeral_key_y: Set(vec![3; 32]),
            view_tag: Set(1),
            token_id: Set(vec![4; 32]),
            amount: Set(vec![5; 32]),
            is_plaintext: Set(true),
            event_item_index: Set(0),
            chain_tx_hash: Set(vec![6; 32]),
            block_hash: Set(vec![7; 32]),
            published_block: Set(10),
            published_tx_index: Set(0),
            published_log_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;
        curvy_committed_note::ActiveModel {
            batch_index: Set(vec![1; 32]),
            note_id: Set(vec![1; 32]),
            event_item_index: Set(0),
            chain_tx_hash: Set(vec![6; 32]),
            block_hash: Set(vec![7; 32]),
            published_block: Set(10),
            published_tx_index: Set(0),
            published_log_index: Set(1),
            leaf_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;
        curvy_committed_nullifier::ActiveModel {
            batch_index: Set(vec![1; 32]),
            nullifier: Set(vec![8; 32]),
            event_item_index: Set(0),
            chain_tx_hash: Set(vec![6; 32]),
            block_hash: Set(vec![7; 32]),
            published_block: Set(10),
            published_tx_index: Set(0),
            published_log_index: Set(2),
            nullifier_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;
        curvy_shard_root::ActiveModel {
            tree_version: Set(1),
            shard_height: Set(1),
            shard_index: Set(0),
            root: Set(vec![9; 32]),
            block_hash: Set(vec![7; 32]),
            chain_tx_hash: Set(vec![6; 32]),
            completion_block: Set(10),
            completion_tx_index: Set(0),
            completion_log_index: Set(3),
            completion_event_item_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;
        curvy_sync_checkpoint::ActiveModel {
            block_number: Set(10),
            block_hash: Set(vec![7; 32]),
            aggregator_address: Set(vec![0x44; 20]),
            tree_version: Set(1),
            tree_depth: Set(1),
            shard_height: Set(1),
            leaf_count: Set(1),
            nullifier_count: Set(1),
            shard_count: Set(1),
            root: Set(vec![9; 32]),
            frontier_snapshot: Set(vec![0]),
            ..Default::default()
        }
        .insert(c)
        .await?;

        let service_type_id = service_type::ActiveModel {
            service_type: Set(vec![0xAA; 32]),
            ..Default::default()
        }
        .insert(c)
        .await?
        .id;
        service_type_state::ActiveModel {
            service_type_id: Set(service_type_id),
            owner_address: Set(Some(vec![0x11; 20])),
            requirement_address: Set(None),
            registration_burn: Set(vec![0u8; 32]),
            update_burn: Set(vec![0u8; 32]),
            published_block: Set(10),
            published_tx_index: Set(0),
            published_log_index: Set(0),
            ..Default::default()
        }
        .insert(c)
        .await?;
        let service_entry_id = service_entry::ActiveModel {
            service_type_id: Set(service_type_id),
            node_address: Set(vec![0x22; 20]),
            ..Default::default()
        }
        .insert(c)
        .await?
        .id;
        service_entry_state::ActiveModel {
            service_entry_id: Set(service_entry_id),
            safe_address: Set(Some(vec![0x33; 20])),
            metadata: Set(Some(vec![1, 2, 3])),
            registered_at: Set(None),
            updated_at: Set(None),
            deregistered: Set(false),
            published_block: Set(10),
            published_tx_index: Set(0),
            published_log_index: Set(1),
            ..Default::default()
        }
        .insert(c)
        .await?;

        assert_eq!(
            ServiceRegistryConfig::find().count(c).await?,
            1,
            "the service registry config singleton is seeded at startup"
        );
        let seeded_config = db.get_service_registry_config(None).await?;
        db.set_type_registration_fee(None, HoprBalance::from(9u32), 500, 0, 0)
            .await?;

        assert!(!db.index_is_empty().await?);

        db.clear_index_db(None).await?;

        assert!(db.index_is_empty().await?);
        assert_eq!(Account::find().count(c).await?, 0);
        assert_eq!(Announcement::find().count(c).await?, 0);
        assert_eq!(Channel::find().count(c).await?, 0);
        assert_eq!(ChannelState::find().count(c).await?, 0);
        assert_eq!(CurvyPendingNote::find().count(c).await?, 0);
        assert_eq!(CurvyCommittedNote::find().count(c).await?, 0);
        assert_eq!(CurvyCommittedNullifier::find().count(c).await?, 0);
        assert_eq!(CurvyShardRoot::find().count(c).await?, 0);
        assert_eq!(CurvySyncCheckpoint::find().count(c).await?, 0);
        assert_eq!(HoprSafeContract::find().count(c).await?, 0);
        assert_eq!(HoprSafeContractState::find().count(c).await?, 0);
        assert_eq!(HoprSafeOwnerState::find().count(c).await?, 0);
        assert_eq!(HoprSafeThresholdState::find().count(c).await?, 0);
        assert_eq!(HoprSafeRedeemedStats::find().count(c).await?, 0);
        assert_eq!(HoprNodeSafeRegistration::find().count(c).await?, 0);
        assert_eq!(HoprBalanceEntity::find().count(c).await?, 0);
        assert_eq!(NativeBalance::find().count(c).await?, 0);
        assert_eq!(ServiceTypeEntity::find().count(c).await?, 0);
        assert_eq!(ServiceTypeState::find().count(c).await?, 0);
        assert_eq!(ServiceEntry::find().count(c).await?, 0);
        assert_eq!(ServiceEntryState::find().count(c).await?, 0);

        // Both singletons are re-created with default values.
        assert_eq!(db.get_indexer_data(None).await?.ticket_price, None);
        assert_eq!(
            db.get_service_registry_config(None).await?,
            seeded_config,
            "the wipe must reset the service registry config to its seeded values"
        );

        // A replayed registry event applies even though it is older than the wiped position.
        db.set_type_registration_fee(None, HoprBalance::from(7u32), 20, 0, 0)
            .await?;
        assert_eq!(
            db.get_service_registry_config(None).await?.type_registration_fee,
            HoprBalance::from(7u32)
        );

        Ok(())
    }
}
