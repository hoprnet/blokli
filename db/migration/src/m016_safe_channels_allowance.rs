use sea_orm_migration::prelude::*;

/// Stores the wxHOPR allowance that each indexed Safe grants to the Channels contract.
///
/// One row per Safe (`hopr_safe_channels_allowance`), written by:
///
/// * the Safe snapshot read from the chain (`owners`, `threshold` and this allowance, pinned at one block), which also
///   backfills Safes indexed before this migration,
/// * live `Approval` logs of an indexed Safe for the Channels contract.
///
/// The position `(block, tx index, log index)` of the last write keeps older data from overwriting newer data.
/// Approvals of other spenders and of Safes that are not indexed are not stored.
#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(HoprSafeChannelsAllowance::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(HoprSafeChannelsAllowance::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(HoprSafeChannelsAllowance::HoprSafeContractId)
                            .big_integer()
                            .not_null()
                            .unique_key(),
                    )
                    // A full uint256: an allowance can be `type(uint256).max`, which a 12-byte balance cannot hold.
                    .col(
                        ColumnDef::new(HoprSafeChannelsAllowance::Allowance)
                            .binary_len(32)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(HoprSafeChannelsAllowance::PublishedBlock)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(HoprSafeChannelsAllowance::PublishedTxIndex)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(HoprSafeChannelsAllowance::PublishedLogIndex)
                            .big_integer()
                            .not_null(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(
                                HoprSafeChannelsAllowance::Table,
                                HoprSafeChannelsAllowance::HoprSafeContractId,
                            )
                            .to(HoprSafeContract::Table, HoprSafeContract::Id)
                            .on_delete(ForeignKeyAction::Cascade)
                            .on_update(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(HoprSafeChannelsAllowance::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum HoprSafeChannelsAllowance {
    Table,
    Id,
    HoprSafeContractId,
    Allowance,
    PublishedBlock,
    PublishedTxIndex,
    PublishedLogIndex,
}

#[derive(DeriveIden)]
enum HoprSafeContract {
    Table,
    Id,
}
