//! Single list of the index tables, shared by every wipe and emptiness check.
//!
//! `chain_info` is left out, callers that wipe the database delete it separately. The
//! `service_registry_config` singleton is seeded at startup, so it is wiped with the other
//! tables but ignored by the emptiness check: a freshly migrated database must count as empty.

use blokli_db_entity::prelude::{
    Account, AccountState, Announcement, Channel, ChannelState, CurvyCommittedNote, CurvyCommittedNullifier,
    CurvyPendingNote, CurvyShardRoot, CurvySyncCheckpoint, HoprBalance, HoprNodeSafeRegistration, HoprSafeContract,
    HoprSafeContractState, HoprSafeOwnerState, HoprSafeRedeemedStats, HoprSafeThresholdState, NativeBalance,
    ServiceEntry, ServiceEntryState, ServiceRegistryConfig, ServiceType as ServiceTypeEntity, ServiceTypeState,
};
use sea_orm::{ConnectionTrait, EntityTrait};

use crate::errors::Result;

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
