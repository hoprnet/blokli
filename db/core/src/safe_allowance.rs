//! The wxHOPR allowance that each indexed Safe grants to the Channels contract.
//!
//! One row per Safe in `hopr_safe_channels_allowance`. Writes come from two sources:
//!
//! * the Safe snapshot read from the chain at a block, which reflects the state at the end of that block, and
//! * live `Approval` logs of the Safe for the Channels contract.
//!
//! Each write carries its chain position. A write at or before the stored position is ignored, so a replayed
//! log or a stale snapshot cannot overwrite newer data. A Safe that is not indexed has no row and is never
//! written.

use async_trait::async_trait;
use blokli_db_entity::{
    hopr_safe_channels_allowance, hopr_safe_contract,
    prelude::{HoprSafeChannelsAllowance, HoprSafeContract},
};
use hopr_types::primitive::prelude::{Address, HoprBalance, IntoEndian};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set};

use crate::{BlokliDb, BlokliDbGeneralModelOperations, DbSqlError, OptTx, Result};

/// Chain position `(block, tx index, log index)` of a write.
pub type AllowancePosition = (u64, u64, u64);

/// Position of a snapshot read at the end of `block`: after every log of that block.
pub fn snapshot_position(block: u64) -> AllowancePosition {
    (block, i64::MAX.cast_unsigned(), i64::MAX.cast_unsigned())
}

fn position_to_i64(position: AllowancePosition) -> Result<(i64, i64, i64)> {
    let convert = |value: u64, what: &str| {
        i64::try_from(value).map_err(|_| DbSqlError::Construction(format!("{what} {value} does not fit into i64")))
    };
    Ok((
        convert(position.0, "block")?,
        convert(position.1, "tx index")?,
        convert(position.2, "log index")?,
    ))
}

fn allowance_from_bytes(bytes: &[u8]) -> Result<HoprBalance> {
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| DbSqlError::Construction(format!("invalid allowance length: {}", bytes.len())))?;
    Ok(HoprBalance::from_be_bytes(bytes))
}

#[async_trait]
pub trait BlokliDbSafeAllowanceOperations: BlokliDbGeneralModelOperations {
    /// Records the Channels allowance of an indexed Safe as of `position`.
    ///
    /// Returns the new allowance when the stored value changed, and `None` when nothing changed: the Safe is
    /// not indexed, the stored row is at or after `position`, or the value is the same.
    async fn set_safe_channels_allowance<'a>(
        &'a self,
        tx: OptTx<'a>,
        safe_address: Address,
        allowance: HoprBalance,
        position: AllowancePosition,
    ) -> Result<Option<HoprBalance>>;

    /// Returns the stored Channels allowance of a Safe, or `None` when the Safe is not indexed or not read yet.
    async fn get_safe_channels_allowance<'a>(
        &'a self,
        tx: OptTx<'a>,
        safe_address: Address,
    ) -> Result<Option<HoprBalance>>;
}

#[async_trait]
impl BlokliDbSafeAllowanceOperations for BlokliDb {
    async fn set_safe_channels_allowance<'a>(
        &'a self,
        tx: OptTx<'a>,
        safe_address: Address,
        allowance: HoprBalance,
        position: AllowancePosition,
    ) -> Result<Option<HoprBalance>> {
        let position = position_to_i64(position)?;
        let tx = self.nest_transaction(tx).await?;

        let Some(safe) = HoprSafeContract::find()
            .filter(hopr_safe_contract::Column::Address.eq(safe_address.as_ref().to_vec()))
            .one(tx.as_ref())
            .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };

        let stored = HoprSafeChannelsAllowance::find()
            .filter(hopr_safe_channels_allowance::Column::HoprSafeContractId.eq(safe.id))
            .one(tx.as_ref())
            .await?;
        let allowance_bytes = allowance.to_be_bytes().to_vec();

        let changed = match stored {
            Some(row) => {
                let stored_position = (row.published_block, row.published_tx_index, row.published_log_index);
                if stored_position >= position {
                    tx.commit().await?;
                    return Ok(None);
                }
                let changed = row.allowance != allowance_bytes;
                let mut row = row.into_active_model();
                row.allowance = Set(allowance_bytes);
                row.published_block = Set(position.0);
                row.published_tx_index = Set(position.1);
                row.published_log_index = Set(position.2);
                row.update(tx.as_ref()).await?;
                changed
            }
            None => {
                hopr_safe_channels_allowance::ActiveModel {
                    hopr_safe_contract_id: Set(safe.id),
                    allowance: Set(allowance_bytes),
                    published_block: Set(position.0),
                    published_tx_index: Set(position.1),
                    published_log_index: Set(position.2),
                    ..Default::default()
                }
                .insert(tx.as_ref())
                .await?;
                true
            }
        };

        tx.commit().await?;
        Ok(changed.then_some(allowance))
    }

    async fn get_safe_channels_allowance<'a>(
        &'a self,
        tx: OptTx<'a>,
        safe_address: Address,
    ) -> Result<Option<HoprBalance>> {
        let tx = self.nest_transaction(tx).await?;
        let row = HoprSafeChannelsAllowance::find()
            .inner_join(HoprSafeContract)
            .filter(hopr_safe_contract::Column::Address.eq(safe_address.as_ref().to_vec()))
            .one(tx.as_ref())
            .await?;
        tx.commit().await?;
        row.map(|row| allowance_from_bytes(&row.allowance)).transpose()
    }
}

#[cfg(test)]
mod tests {
    use hopr_types::primitive::prelude::{Address, HoprBalance, U256};

    use super::{BlokliDbSafeAllowanceOperations, snapshot_position};
    use crate::{db::BlokliDb, safe_contracts::BlokliDbSafeContractOperations};

    fn address(byte: u8) -> Address {
        [byte; 20].into()
    }

    fn wxhopr(amount: u64) -> HoprBalance {
        HoprBalance::new_base(amount)
    }

    async fn db_with_safe() -> anyhow::Result<BlokliDb> {
        let db = BlokliDb::new_in_memory().await?;
        db.create_safe_contract(None, address(1), address(2), address(3), 100, 0, 0)
            .await?;
        Ok(db)
    }

    #[tokio::test]
    async fn unindexed_safe_is_not_stored() -> anyhow::Result<()> {
        let db = db_with_safe().await?;
        assert_eq!(
            db.set_safe_channels_allowance(None, address(9), wxhopr(5), (101, 0, 0))
                .await?,
            None
        );
        assert_eq!(db.get_safe_channels_allowance(None, address(9)).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn newer_writes_replace_and_report_changes() -> anyhow::Result<()> {
        let db = db_with_safe().await?;
        assert_eq!(db.get_safe_channels_allowance(None, address(1)).await?, None);

        assert_eq!(
            db.set_safe_channels_allowance(None, address(1), wxhopr(1000), (101, 0, 0))
                .await?,
            Some(wxhopr(1000))
        );
        // Same value at a newer position: stored, but not a change.
        assert_eq!(
            db.set_safe_channels_allowance(None, address(1), wxhopr(1000), (101, 0, 1))
                .await?,
            None
        );
        assert_eq!(
            db.set_safe_channels_allowance(None, address(1), wxhopr(962), (102, 3, 0))
                .await?,
            Some(wxhopr(962))
        );
        assert_eq!(
            db.get_safe_channels_allowance(None, address(1)).await?,
            Some(wxhopr(962))
        );
        Ok(())
    }

    #[tokio::test]
    async fn older_writes_are_ignored() -> anyhow::Result<()> {
        let db = db_with_safe().await?;
        db.set_safe_channels_allowance(None, address(1), wxhopr(962), (102, 3, 0))
            .await?;

        // A replayed log and a log of an earlier block.
        for position in [(102, 3, 0), (102, 2, 9), (101, 0, 0)] {
            assert_eq!(
                db.set_safe_channels_allowance(None, address(1), wxhopr(1), position)
                    .await?,
                None
            );
        }
        assert_eq!(
            db.get_safe_channels_allowance(None, address(1)).await?,
            Some(wxhopr(962))
        );
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_wins_over_logs_of_its_block_only() -> anyhow::Result<()> {
        let db = db_with_safe().await?;
        db.set_safe_channels_allowance(None, address(1), wxhopr(500), snapshot_position(102))
            .await?;

        // A log of the snapshot block is already contained in the snapshot.
        assert_eq!(
            db.set_safe_channels_allowance(None, address(1), wxhopr(1), (102, 7, 7))
                .await?,
            None
        );
        // A stale snapshot is ignored, a log of a later block is applied.
        assert_eq!(
            db.set_safe_channels_allowance(None, address(1), wxhopr(2), snapshot_position(101))
                .await?,
            None
        );
        assert_eq!(
            db.set_safe_channels_allowance(None, address(1), wxhopr(462), (103, 0, 0))
                .await?,
            Some(wxhopr(462))
        );
        Ok(())
    }

    #[tokio::test]
    async fn max_uint256_allowance_round_trips() -> anyhow::Result<()> {
        let db = db_with_safe().await?;
        let max = HoprBalance::from(U256::MAX);
        db.set_safe_channels_allowance(None, address(1), max, (101, 0, 0))
            .await?;
        assert_eq!(db.get_safe_channels_allowance(None, address(1)).await?, Some(max));
        Ok(())
    }
}
