use std::{collections::BTreeSet, sync::Arc};

use blokli_chain_rpc::BlockWithLogs;
use blokli_chain_types::AlloyAddressExt;
use blokli_db::{db::BlokliDb, info::BlokliDbInfoOperations, safe_contracts::BlokliDbSafeContractOperations};
use futures::poll;
use hopr_bindings::{
    exports::alloy::primitives::{Address as AlloyAddress, U256},
    hopr_token::HoprToken::Approval,
};
use hopr_types::primitive::prelude::Address;

use super::Indexer;
use crate::{
    handlers::{
        ContractEventHandlers,
        test_utils::test_helpers::{
            CHANNELS_ADDR, ClonableMockOperations, MockIndexerRpcOperations, SAFE_INSTANCE_ADDR, TOKEN_ADDR,
            event_to_log, event_to_log_at_block, init_handlers_with_events,
        },
    },
    state::IndexerEvent,
    traits::PrefetchedLogData,
};

type TestIndexer = Indexer<ClonableMockOperations, ContractEventHandlers<ClonableMockOperations, BlokliDb>, BlokliDb>;

fn approval(value: U256) -> Approval {
    Approval {
        owner: AlloyAddress::from_hopr_address(*SAFE_INSTANCE_ADDR),
        spender: AlloyAddress::from_hopr_address(*CHANNELS_ADDR),
        value,
    }
}

#[tokio::test]
async fn allowance_update_uses_coordinated_committed_block_path() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;
    db.create_safe_contract(
        None,
        *SAFE_INSTANCE_ADDR,
        Address::from([0x11; 20]),
        Address::from([0x22; 20]),
        1,
        0,
        0,
    )
    .await?;
    let rpc = ClonableMockOperations {
        inner: Arc::new(MockIndexerRpcOperations::new()),
    };
    let (handlers, state, mut receiver) = init_handlers_with_events(rpc, db.clone());
    let log = event_to_log(approval(U256::MAX), *TOKEN_ADDR);
    let block = BlockWithLogs {
        block_id: log.block_number,
        logs: BTreeSet::from([log]),
    };
    TestIndexer::store_block_logs(&db, &handlers, &block).await?;

    // Snapshot initialization excludes block processing until its watermark lock is released.
    let watermark = state.acquire_watermark_lock().await;
    let mut processing = Box::pin(TestIndexer::process_block(
        &db,
        &handlers,
        block,
        false,
        true,
        &state,
        true,
        PrefetchedLogData::default(),
    ));
    assert!(poll!(&mut processing).is_pending());
    assert!(receiver.try_recv().is_err());
    drop(watermark);
    assert!(processing.await.is_some());

    assert_eq!(db.get_indexer_state_info(None).await?.latest_block_number, 10);
    assert!(matches!(
        *receiver.try_recv()?,
        IndexerEvent::SafeHoprAllowanceUpdated { .. }
    ));
    assert!(receiver.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn approval_reorg_signals_shutdown_and_skips_removed_logs() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;
    db.create_safe_contract(
        None,
        *SAFE_INSTANCE_ADDR,
        Address::from([0x11; 20]),
        Address::from([0x22; 20]),
        1,
        0,
        0,
    )
    .await?;
    let rpc = ClonableMockOperations {
        inner: Arc::new(MockIndexerRpcOperations::new()),
    };
    let (handlers, state, mut receiver) = init_handlers_with_events(rpc, db.clone());
    let mut shutdown = state.subscribe_to_shutdown();
    let mut removed = event_to_log(approval(U256::MAX), *TOKEN_ADDR);
    removed.removed = true;
    let removed_block = BlockWithLogs {
        block_id: removed.block_number,
        logs: BTreeSet::from([removed]),
    };
    TestIndexer::store_block_logs(&db, &handlers, &removed_block).await?;
    assert!(
        TestIndexer::process_block(
            &db,
            &handlers,
            removed_block,
            false,
            true,
            &state,
            true,
            PrefetchedLogData::default(),
        )
        .await
        .is_some()
    );
    assert!(shutdown.try_recv().is_ok());
    assert!(receiver.try_recv().is_err(), "removed Approval must not be published");

    let replacement = event_to_log_at_block(approval(U256::ZERO), *TOKEN_ADDR, 11, 0, 0);
    let block = BlockWithLogs {
        block_id: replacement.block_number,
        logs: BTreeSet::from([replacement]),
    };
    TestIndexer::store_block_logs(&db, &handlers, &block).await?;
    assert!(
        TestIndexer::process_block(
            &db,
            &handlers,
            block,
            false,
            true,
            &state,
            true,
            PrefetchedLogData::default(),
        )
        .await
        .is_some()
    );

    assert!(
        shutdown.try_recv().is_err(),
        "replacement must not signal another reorg"
    );
    match receiver.try_recv()?.as_ref() {
        IndexerEvent::SafeHoprAllowanceUpdated { allowance, .. } => assert_eq!(allowance.amount().to_string(), "0"),
        event => panic!("Expected replacement Approval update, got {event:?}"),
    }
    assert!(receiver.try_recv().is_err(), "removed Approval must not be published");
    Ok(())
}
