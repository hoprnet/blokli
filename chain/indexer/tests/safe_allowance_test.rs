//! Runs the indexer end to end (public API only) to check how a Safe's wxHOPR allowance to the Channels contract
//! is stored and published.
//!
//! The RPC is a small in-memory fake: it serves the Safe snapshot (owners, threshold and allowance) and streams the
//! given live blocks.

use std::{
    collections::{BTreeSet, VecDeque},
    env,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_broadcast::Receiver;
use async_trait::async_trait;
use blokli_chain_indexer::{
    IndexerConfig, IndexerState, block::Indexer, handlers::ContractEventHandlers, state::IndexerEvent,
};
use blokli_chain_rpc::{
    BlockWithLogs, FilterSet, HoprIndexerRpcOperations, Log, SafeOwnersSnapshot,
    errors::{Result as RpcResult, RpcError},
};
use blokli_chain_types::{AlloyAddressExt, ContractAddresses};
use blokli_db::{
    db::BlokliDb, safe_allowance::BlokliDbSafeAllowanceOperations, safe_contracts::BlokliDbSafeContractOperations,
};
use futures::{Stream, StreamExt, future::AbortHandle, stream};
use hopr_bindings::{
    exports::alloy::{
        primitives::{Address as AlloyAddress, B256, U256},
        sol_types::private::IntoLogData,
    },
    hopr_token::HoprToken::Approval,
};
use hopr_types::{
    crypto::types::Hash,
    primitive::prelude::{Address, HoprBalance, IntoEndian, SerializableLog, XDaiBalance, XHoprBalance},
};

/// The last block the fake chain reports; live indexing starts right after it.
const HEAD: u64 = 10;

fn address(byte: u8) -> Address {
    Address::from([byte; 20])
}

fn safe() -> Address {
    address(0x5a)
}

fn token() -> Address {
    address(0x47)
}

fn channels() -> Address {
    address(0xba)
}

fn contracts() -> ContractAddresses {
    ContractAddresses {
        channels: channels(),
        token: token(),
        node_safe_registry: address(0x0d),
        announcements: address(0x11),
        ticket_price_oracle: address(0x12),
        winning_probability_oracle: address(0x13),
        xhopr_token: address(0x58),
        service_registry: address(0x9a),
        ..ContractAddresses::default()
    }
}

fn wxhopr(amount: u64) -> HoprBalance {
    HoprBalance::new_base(amount)
}

/// An `Approval` of wxHOPR at `(block, 0, log_index)`.
fn approval_log(owner: Address, spender: Address, amount: HoprBalance, block: u64, log_index: u64) -> SerializableLog {
    let event = Approval {
        owner: AlloyAddress::from_hopr_address(owner),
        spender: AlloyAddress::from_hopr_address(spender),
        value: U256::from_be_bytes(amount.to_be_bytes()),
    };
    let data = event.to_log_data();
    SerializableLog {
        address: token(),
        topics: data.topics().iter().map(|topic| topic.0).collect(),
        data: data.data.to_vec(),
        block_number: block,
        log_index,
        tx_hash: Hash::create(&[&block.to_be_bytes(), &log_index.to_be_bytes()]).into(),
        block_hash: Hash::create(&[&block.to_be_bytes()]).into(),
        ..Default::default()
    }
}

fn block(block_id: u64, logs: impl IntoIterator<Item = SerializableLog>) -> BlockWithLogs {
    BlockWithLogs {
        block_id,
        logs: BTreeSet::from_iter(logs),
    }
}

/// In-memory chain: the Safe snapshot read returns `snapshot_allowance`, and the live stream yields `live_blocks`
/// and then stays open.
#[derive(Clone)]
struct FakeRpc {
    snapshot_allowance: HoprBalance,
    live_blocks: Arc<Mutex<VecDeque<BlockWithLogs>>>,
    live_started: Arc<AtomicBool>,
}

impl FakeRpc {
    fn new(snapshot_allowance: HoprBalance, live_blocks: Vec<BlockWithLogs>) -> Self {
        Self {
            snapshot_allowance,
            live_blocks: Arc::new(Mutex::new(live_blocks.into())),
            live_started: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn unused(what: &str) -> RpcError {
    RpcError::Other(format!("{what} is not used by this test"))
}

#[async_trait]
impl HoprIndexerRpcOperations for FakeRpc {
    async fn block_number(&self) -> RpcResult<u64> {
        Ok(HEAD)
    }

    async fn block_hash(&self, _block: u64) -> RpcResult<Option<Hash>> {
        Ok(None)
    }

    async fn get_transaction_sender(&self, _tx_hash: Hash) -> RpcResult<Address> {
        Err(unused("get_transaction_sender"))
    }

    async fn get_transaction_bytes(&self, _tx_hash: Hash) -> RpcResult<Vec<u8>> {
        Err(unused("get_transaction_bytes"))
    }

    fn try_stream_logs<'a>(
        &'a self,
        _start_block_number: u64,
        _filters: FilterSet,
        is_synced: bool,
    ) -> RpcResult<Pin<Box<dyn Stream<Item = BlockWithLogs> + Send + 'a>>> {
        if !is_synced {
            return Ok(Box::pin(stream::empty()));
        }
        let blocks: Vec<BlockWithLogs> = self
            .live_blocks
            .lock()
            .map(|mut blocks| blocks.drain(..).collect())
            .unwrap_or_default();
        self.live_started.store(true, Ordering::SeqCst);
        Ok(Box::pin(stream::iter(blocks).chain(stream::pending())))
    }

    async fn get_logs_for_address(
        &self,
        _address: Address,
        _topics: Vec<B256>,
        _from_block: u64,
        _to_block: u64,
    ) -> RpcResult<Vec<Log>> {
        Ok(Vec::new())
    }

    async fn get_safe_owners_and_threshold(
        &self,
        _safe_address: Address,
        _block: u64,
    ) -> RpcResult<SafeOwnersSnapshot> {
        Ok(SafeOwnersSnapshot {
            owners: vec![address(0x0e)],
            threshold: 1,
            channels_allowance: self.snapshot_allowance,
        })
    }

    async fn get_xdai_balance(&self, _address: Address) -> RpcResult<XDaiBalance> {
        Err(unused("get_xdai_balance"))
    }

    async fn get_hopr_balance(&self, _address: Address) -> RpcResult<HoprBalance> {
        Err(unused("get_hopr_balance"))
    }

    async fn get_xhopr_balance(&self, _address: Address) -> RpcResult<XHoprBalance> {
        Err(unused("get_xhopr_balance"))
    }

    async fn get_hopr_allowance(&self, _owner: Address, _spender: Address) -> RpcResult<HoprBalance> {
        Err(unused("get_hopr_allowance"))
    }

    async fn get_transaction_count(&self, _address: Address) -> RpcResult<u64> {
        Err(unused("get_transaction_count"))
    }

    async fn get_channel_closure_notice_period(&self) -> RpcResult<Duration> {
        Ok(Duration::from_secs(1))
    }

    async fn get_hopr_module_from_safe(&self, _safe_address: Address) -> RpcResult<Option<Address>> {
        Ok(None)
    }
}

/// A database with one indexed Safe.
async fn db_with_safe() -> anyhow::Result<BlokliDb> {
    let db = BlokliDb::new_in_memory().await?;
    db.create_safe_contract(None, safe(), address(0x21), address(0x22), 1, 0, 0)
        .await?;
    Ok(db)
}

/// Starts the indexer at `HEAD + 1`, so it goes straight to live indexing.
async fn start_indexer(rpc: &FakeRpc, db: &BlokliDb, state: &IndexerState) -> anyhow::Result<AbortHandle> {
    let handlers = ContractEventHandlers::new(contracts(), db.clone(), rpc.clone(), state.clone(), false);
    let config = IndexerConfig::new(
        HEAD + 1,
        true,
        false,
        false,
        None,
        None,
        env::temp_dir().join("blokli_safe_allowance_test").display().to_string(),
        1000,
        10,
    );
    let start = Indexer::new(rpc.clone(), handlers, db.clone(), config, state.clone())
        .without_panic_on_completion()
        .start();
    Ok(tokio::time::timeout(Duration::from_secs(10), start).await??)
}

/// Waits until the stored allowance of the Safe equals `expected`.
async fn wait_for_stored(db: &BlokliDb, expected: HoprBalance) -> anyhow::Result<()> {
    for _ in 0..200 {
        if db.get_safe_channels_allowance(None, safe()).await? == Some(expected) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    anyhow::bail!(
        "stored allowance is {:?}, expected {expected}",
        db.get_safe_channels_allowance(None, safe()).await?
    )
}

/// Drains the published allowance updates of the Safe.
fn published_allowances(events: &mut Receiver<Arc<IndexerEvent>>) -> Vec<HoprBalance> {
    let mut allowances = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let IndexerEvent::SafeHoprAllowanceUpdated {
            safe: updated,
            allowance,
        } = *event
        {
            if updated == safe() {
                allowances.push(allowance);
            }
        }
    }
    allowances
}

#[tokio::test]
async fn live_approval_of_an_indexed_safe_is_stored_and_published_after_its_block() -> anyhow::Result<()> {
    let live = block(
        HEAD + 1,
        [
            approval_log(safe(), channels(), wxhopr(962), HEAD + 1, 0),
            // Dropped: another spender, and a Safe that is not indexed.
            approval_log(safe(), address(0x77), wxhopr(1), HEAD + 1, 1),
            approval_log(address(0x78), channels(), wxhopr(2), HEAD + 1, 2),
        ],
    );
    let rpc = FakeRpc::new(wxhopr(1000), vec![live]);
    let db = db_with_safe().await?;
    let state = IndexerState::default();
    let mut events = state.subscribe_to_events();

    // While a subscription holds the watermark lock to capture its snapshot, the block must not be committed and
    // published.
    let lock = state.acquire_watermark_lock().await;
    let abort = start_indexer(&rpc, &db, &state).await?;
    for _ in 0..200 {
        if rpc.live_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(rpc.live_started.load(Ordering::SeqCst), "live indexing did not start");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !published_allowances(&mut events).contains(&wxhopr(962)),
        "the block must not be published while the watermark lock is held"
    );
    drop(lock);

    wait_for_stored(&db, wxhopr(962)).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let published = published_allowances(&mut events);
    abort.abort();

    assert_eq!(published.last(), Some(&wxhopr(962)), "published: {published:?}");
    assert!(!published.contains(&wxhopr(1)) && !published.contains(&wxhopr(2)));
    assert_eq!(db.get_safe_channels_allowance(None, address(0x78)).await?, None);
    Ok(())
}

#[tokio::test]
async fn removed_approval_signals_a_reorg_and_is_not_applied() -> anyhow::Result<()> {
    let mut removed = approval_log(safe(), channels(), wxhopr(5), HEAD + 1, 0);
    removed.removed = true;
    let replacement = approval_log(safe(), channels(), wxhopr(0), HEAD + 2, 0);
    let rpc = FakeRpc::new(
        wxhopr(1000),
        vec![block(HEAD + 1, [removed]), block(HEAD + 2, [replacement])],
    );
    let db = db_with_safe().await?;
    let state = IndexerState::default();
    let mut events = state.subscribe_to_events();
    let mut shutdown = state.subscribe_to_shutdown();
    let abort = start_indexer(&rpc, &db, &state).await?;

    wait_for_stored(&db, wxhopr(0)).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let published = published_allowances(&mut events);
    abort.abort();

    assert!(shutdown.try_recv().is_ok(), "the removed log must signal a reorg");
    assert!(!published.contains(&wxhopr(5)), "published: {published:?}");
    assert_eq!(published.last(), Some(&wxhopr(0)), "published: {published:?}");
    Ok(())
}
