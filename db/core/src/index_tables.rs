//! Single list of the index tables, shared by every wipe and emptiness check.
//!
//! `chain_info` is left out, callers that wipe the database delete it separately. The
//! `service_registry_config` singleton is seeded at startup, so it is wiped with the other
//! tables but ignored by the emptiness check: a freshly migrated database must count as empty.
//!
//! The indexer updates both singleton rows in place and fails if they are missing. A wipe on a
//! running daemon must call [`insert_missing_singletons`] before indexing continues.

use blokli_db_entity::{
    chain_info,
    prelude::{
        Account, AccountState, Announcement, ChainInfo, Channel, ChannelState, CurvyCommittedNote,
        CurvyCommittedNullifier, CurvyPendingNote, CurvyShardRoot, CurvySyncCheckpoint, HoprBalance,
        HoprNodeSafeRegistration, HoprSafeContract, HoprSafeContractState, HoprSafeOwnerState, HoprSafeRedeemedStats,
        HoprSafeThresholdState, NativeBalance, ServiceEntry, ServiceEntryState, ServiceRegistryConfig,
        ServiceType as ServiceTypeEntity, ServiceTypeState,
    },
    service_registry_config,
};
use sea_orm::{ConnectionTrait, EntityTrait, Set, sea_query::OnConflict};

use crate::{SINGULAR_TABLE_FIXED_ID, errors::Result};

/// Inserts the `chain_info` and `service_registry_config` rows with default values.
///
/// Rows that already exist are left unchanged.
pub(crate) async fn insert_missing_singletons<C: ConnectionTrait>(conn: &C) -> Result<()> {
    ChainInfo::insert(chain_info::ActiveModel {
        id: Set(SINGULAR_TABLE_FIXED_ID),
        ..Default::default()
    })
    .on_conflict(OnConflict::column(chain_info::Column::Id).do_nothing().to_owned())
    .exec_without_returning(conn)
    .await?;

    // The registry-wide values stay at their defaults until the first config event.
    ServiceRegistryConfig::insert(service_registry_config::ActiveModel {
        id: Set(SINGULAR_TABLE_FIXED_ID),
        ..Default::default()
    })
    .on_conflict(
        OnConflict::column(service_registry_config::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(conn)
    .await?;

    Ok(())
}

macro_rules! index_tables {
    ($($entity:ty),+ $(,)?; singletons: $($singleton:ty),+ $(,)?) => {
        /// Deletes all rows of every index table, children before parents.
        pub(crate) async fn delete_all_index_rows<C: ConnectionTrait>(conn: &C) -> Result<()> {
            $( <$entity as EntityTrait>::delete_many().exec(conn).await?; )+
            $( <$singleton as EntityTrait>::delete_many().exec(conn).await?; )+
            Ok(())
        }

        /// Returns `true` if every index table, except the seeded singletons, is empty.
        pub(crate) async fn all_index_tables_empty<C: ConnectionTrait>(conn: &C) -> Result<bool> {
            $(
                if <$entity as EntityTrait>::find().one(conn).await?.is_some() {
                    return Ok(false);
                }
            )+
            Ok(true)
        }
    };
}

// Order matters for deletion: children come before the parents they reference.
index_tables!(
    CurvySyncCheckpoint,
    CurvyShardRoot,
    CurvyPendingNote,
    CurvyCommittedNote,
    CurvyCommittedNullifier,
    ChannelState,
    Channel,
    AccountState,
    Announcement,
    Account,
    HoprBalance,
    NativeBalance,
    HoprSafeOwnerState,
    HoprSafeThresholdState,
    HoprSafeContractState,
    HoprSafeRedeemedStats,
    HoprSafeContract,
    HoprNodeSafeRegistration,
    ServiceEntryState,
    ServiceEntry,
    ServiceTypeState,
    ServiceTypeEntity;
    singletons: ServiceRegistryConfig,
);
