use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use blokli_chain_api::BlokliChain;
use blokli_chain_indexer::{IndexerConfig, block::Indexer, handlers::ContractEventHandlers, traits::ChainLogHandler};
use blokli_chain_rpc::{BlockWithLogs, FilterSet, HoprIndexerRpcOperations};
use blokli_chain_types::{ChainConfig, ContractAddresses};
use blokli_db::{api::logs::BlokliDbLogOperations, db::BlokliDb, info::BlokliDbInfoOperations};
use futures::stream::{self, StreamExt};
use hopr_bindings::exports::alloy::primitives::B256;
use hopr_types::{crypto::types::Hash, primitive::prelude::*};
use tempfile::TempDir;
use tokio::sync::Mutex;

#[tokio::test]
async fn persisted_halt_is_visible_before_indexer_start() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;
    db.set_verification_failed_at(Some(11)).await?;
    let chain = BlokliChain::new(
        db,
        ChainConfig {
            chain_id: 100,
            tx_polling_interval: 1000,
            confirmations: 3,
            max_block_range: 100,
            block_range_reprobe_interval: 0,
            indexer_start_block_number: 0,
            max_requests_per_sec: None,
            expected_block_time_ms: 5000,
        },
        ContractAddresses::default(),
        IndexerConfig::default(),
        "http://127.0.0.1:8545".into(),
        Default::default(),
        Default::default(),
    )
    .await?;
    assert!(chain.indexer_state().verification_failed());
    Ok(())
}

/// Mock RPC operations for testing
#[derive(Clone)]
struct MockRpcOperations {
    block_number: u64,
    hopr_balance: HoprBalance,
    xhopr_balance: XHoprBalance,
    xdai_balance: XDaiBalance,
    channel_closure_notice_period: Duration,
}

impl MockRpcOperations {
    fn new() -> Self {
        Self {
            block_number: 2, // Set close to the blocks we'll provide (0, 1, 2)
            hopr_balance: HoprBalance::from(1000u64),
            xhopr_balance: XHoprBalance::from(1000u64),
            xdai_balance: XDaiBalance::from(1000u64),
            channel_closure_notice_period: Duration::from_secs(300), // 5 minutes
        }
    }
}

#[async_trait]
impl HoprIndexerRpcOperations for MockRpcOperations {
    async fn block_number(&self) -> blokli_chain_rpc::errors::Result<u64> {
        Ok(self.block_number)
    }

    async fn block_hash(&self, _block: u64) -> blokli_chain_rpc::errors::Result<Option<Hash>> {
        Ok(None)
    }

    async fn get_transaction_sender(&self, _tx_hash: Hash) -> blokli_chain_rpc::errors::Result<Address> {
        Ok(Address::from([0u8; 20]))
    }

    async fn get_transaction_bytes(&self, _tx_hash: Hash) -> blokli_chain_rpc::errors::Result<Vec<u8>> {
        Ok(vec![])
    }

    async fn get_transaction_bytes_batch(&self, tx_hashes: &[Hash]) -> Vec<blokli_chain_rpc::errors::Result<Vec<u8>>> {
        tx_hashes.iter().map(|_| Ok(vec![])).collect()
    }

    fn try_stream_logs<'a>(
        &'a self,
        start_block_number: u64,
        _filters: FilterSet,
        _is_synced: bool,
    ) -> blokli_chain_rpc::errors::Result<std::pin::Pin<Box<dyn futures::Stream<Item = BlockWithLogs> + Send + 'a>>>
    {
        // Create a stream that emits a few blocks and then waits indefinitely
        // This prevents the stream from terminating immediately
        let blocks = vec![
            BlockWithLogs {
                block_id: start_block_number,
                ..Default::default()
            },
            BlockWithLogs {
                block_id: start_block_number + 1,
                ..Default::default()
            },
            BlockWithLogs {
                block_id: start_block_number + 2,
                ..Default::default()
            },
        ];

        // Create a stream that yields the blocks with delays and then ends
        let stream = stream::iter(blocks).then(|block| async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            block
        });

        Ok(Box::pin(stream))
    }

    async fn get_logs_for_address(
        &self,
        _address: Address,
        _topics: Vec<B256>,
        _from_block: u64,
        _to_block: u64,
    ) -> blokli_chain_rpc::errors::Result<Vec<blokli_chain_rpc::Log>> {
        Ok(vec![])
    }

    async fn get_safe_owners_and_threshold(
        &self,
        _safe_address: Address,
        _block: u64,
    ) -> blokli_chain_rpc::errors::Result<blokli_chain_rpc::SafeOwnersSnapshot> {
        Ok(blokli_chain_rpc::SafeOwnersSnapshot {
            owners: vec![],
            threshold: 1,
        })
    }

    async fn get_xdai_balance(&self, _address: Address) -> blokli_chain_rpc::errors::Result<XDaiBalance> {
        Ok(self.xdai_balance)
    }

    async fn get_hopr_balance(&self, _address: Address) -> blokli_chain_rpc::errors::Result<HoprBalance> {
        Ok(self.hopr_balance)
    }

    async fn get_xhopr_balance(&self, _address: Address) -> blokli_chain_rpc::errors::Result<XHoprBalance> {
        Ok(self.xhopr_balance)
    }

    async fn get_hopr_allowance(
        &self,
        _owner: Address,
        _spender: Address,
    ) -> blokli_chain_rpc::errors::Result<HoprBalance> {
        Ok(self.hopr_balance)
    }

    async fn get_transaction_count(&self, _address: Address) -> blokli_chain_rpc::errors::Result<u64> {
        Ok(0)
    }

    async fn get_channel_closure_notice_period(&self) -> blokli_chain_rpc::errors::Result<Duration> {
        Ok(self.channel_closure_notice_period)
    }

    async fn get_hopr_module_from_safe(
        &self,
        _safe_address: Address,
    ) -> blokli_chain_rpc::errors::Result<Option<Address>> {
        Ok(None)
    }
}

#[tokio::test]
async fn test_indexer_startup() -> anyhow::Result<()> {
    // Setup temporary directory for database
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path();

    // Initialize database
    let db = BlokliDb::new_in_memory().await?;

    // Create mock RPC operations
    let mock_rpc = MockRpcOperations::new();

    // Create contract addresses with some non-zero values
    let contract_addresses = ContractAddresses {
        token: Address::from([1; 20]),
        channels: Address::from([2; 20]),
        announcements: Address::from([3; 20]),
        module_implementation: Address::from([8; 20]),
        node_safe_migration: Address::from([9; 20]),
        node_safe_registry: Address::from([4; 20]),
        ticket_price_oracle: Address::from([5; 20]),
        winning_probability_oracle: Address::from([6; 20]),
        node_stake_factory: Address::from([7; 20]),
        xhopr_token: Address::from([10; 20]),
        curvy_aggregator: Address::default(),
        curvy_vault: Address::default(),
        curvy_portal_factory: Address::default(),
        curvy_shield_router: Address::default(),
        service_registry: Address::from([11; 20]),
    };

    // Create indexer state for subscriptions (must be created before handlers)
    let indexer_state = blokli_chain_indexer::IndexerState::new(1000, 10);

    // Create event handlers
    let handlers = ContractEventHandlers::new(
        contract_addresses,
        db.clone(),
        mock_rpc.clone(),
        indexer_state.clone(),
        false,
    );

    // Initialize logs origin data using the proper contract addresses and topics
    let mut address_topics = vec![];
    for address in handlers.contract_addresses() {
        if address != handlers.contract_addresses_map().token {
            let topics = handlers.contract_address_topics(address);
            for topic in topics {
                address_topics.push((address, Hash::from(topic.0)));
            }
        }
    }
    db.ensure_logs_origin(address_topics).await?;

    // Configure indexer
    let indexer_config = IndexerConfig {
        start_block_number: 0,
        fast_sync: false, // Disable fast sync for testing
        enable_logs_snapshot: false,
        enable_curvy_indexing: false,
        additional_node_stake_factories: vec![],
        logs_snapshot_url: None,
        logs_snapshot_sha256: None,
        data_directory: db_path.to_string_lossy().to_string(),
        event_bus_capacity: 1000,
        shutdown_signal_capacity: 10,
        safe_tx_prefetch: Default::default(),
        ..Default::default()
    };

    // Create indexer
    let indexer = Indexer::new(mock_rpc, handlers, db, indexer_config, indexer_state).without_panic_on_completion(); // Don't panic when stream ends in tests

    // Start indexer
    let indexer_handle = indexer.start().await?;

    // Wait a bit for indexer to process blocks and potentially generate events
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The indexer has started successfully if we got here without errors
    // Events may or may not be generated depending on the logs in the blocks

    // Abort indexer
    indexer_handle.abort();

    // Verify indexer was aborted successfully
    assert!(indexer_handle.is_aborted());

    Ok(())
}

#[tokio::test]
async fn test_indexer_with_fast_sync() -> anyhow::Result<()> {
    // Setup temporary directory for database
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path();

    // Initialize database
    let db = BlokliDb::new_in_memory().await?;

    // Create mock RPC operations
    let mock_rpc = MockRpcOperations::new();

    // Create contract addresses with some non-zero values
    let contract_addresses = ContractAddresses {
        token: Address::from([1; 20]),
        channels: Address::from([2; 20]),
        announcements: Address::from([3; 20]),
        module_implementation: Address::from([8; 20]),
        node_safe_migration: Address::from([9; 20]),
        node_safe_registry: Address::from([4; 20]),
        ticket_price_oracle: Address::from([5; 20]),
        winning_probability_oracle: Address::from([6; 20]),
        node_stake_factory: Address::from([7; 20]),
        xhopr_token: Address::from([10; 20]),
        curvy_aggregator: Address::default(),
        curvy_vault: Address::default(),
        curvy_portal_factory: Address::default(),
        curvy_shield_router: Address::default(),
        service_registry: Address::from([11; 20]),
    };

    // Create indexer state for subscriptions (must be created before handlers)
    let indexer_state = blokli_chain_indexer::IndexerState::new(1000, 10);

    // Create event handlers
    let handlers = ContractEventHandlers::new(
        contract_addresses,
        db.clone(),
        mock_rpc.clone(),
        indexer_state.clone(),
        false,
    );

    // Initialize logs origin data using the proper contract addresses and topics
    let mut address_topics = vec![];
    for address in handlers.contract_addresses() {
        if address != handlers.contract_addresses_map().token {
            let topics = handlers.contract_address_topics(address);
            for topic in topics {
                address_topics.push((address, Hash::from(topic.0)));
            }
        }
    }
    db.ensure_logs_origin(address_topics).await?;

    // Configure indexer with fast sync enabled
    let indexer_config = IndexerConfig {
        start_block_number: 100, // Start from a later block
        fast_sync: true,
        enable_logs_snapshot: false, // Don't try to download snapshots
        enable_curvy_indexing: false,
        additional_node_stake_factories: vec![],
        logs_snapshot_url: None,
        logs_snapshot_sha256: None,
        data_directory: db_path.to_string_lossy().to_string(),
        event_bus_capacity: 1000,
        shutdown_signal_capacity: 10,
        safe_tx_prefetch: Default::default(),
        ..Default::default()
    };

    // Create indexer
    let indexer = Indexer::new(mock_rpc, handlers, db, indexer_config, indexer_state).without_panic_on_completion();

    // Start indexer
    let indexer_handle = indexer.start().await?;

    // Let it run briefly
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Abort indexer
    indexer_handle.abort();

    Ok(())
}

#[tokio::test]
async fn test_indexer_handles_start_block_configuration() -> anyhow::Result<()> {
    // Setup temporary directory for database
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path();

    // Initialize database
    let db = BlokliDb::new_in_memory().await?;

    // Create a custom mock RPC that tracks the start block requested
    #[derive(Clone)]
    struct TrackingMockRpc {
        inner: MockRpcOperations,
        requested_start_block: Arc<Mutex<Option<u64>>>,
    }

    #[async_trait]
    impl HoprIndexerRpcOperations for TrackingMockRpc {
        async fn block_number(&self) -> blokli_chain_rpc::errors::Result<u64> {
            self.inner.block_number().await
        }

        async fn block_hash(&self, block: u64) -> blokli_chain_rpc::errors::Result<Option<Hash>> {
            self.inner.block_hash(block).await
        }

        async fn get_transaction_sender(&self, tx_hash: Hash) -> blokli_chain_rpc::errors::Result<Address> {
            self.inner.get_transaction_sender(tx_hash).await
        }

        async fn get_transaction_bytes(&self, tx_hash: Hash) -> blokli_chain_rpc::errors::Result<Vec<u8>> {
            self.inner.get_transaction_bytes(tx_hash).await
        }

        async fn get_transaction_bytes_batch(
            &self,
            tx_hashes: &[Hash],
        ) -> Vec<blokli_chain_rpc::errors::Result<Vec<u8>>> {
            self.inner.get_transaction_bytes_batch(tx_hashes).await
        }

        fn try_stream_logs<'a>(
            &'a self,
            start_block_number: u64,
            _filters: FilterSet,
            _is_synced: bool,
        ) -> blokli_chain_rpc::errors::Result<std::pin::Pin<Box<dyn futures::Stream<Item = BlockWithLogs> + Send + 'a>>>
        {
            // Record the requested start block
            let requested_start = self.requested_start_block.clone();
            tokio::spawn(async move {
                *requested_start.lock().await = Some(start_block_number);
            });

            // Create a stream that emits a few blocks and then waits indefinitely
            let blocks = vec![
                BlockWithLogs {
                    block_id: start_block_number,
                    ..Default::default()
                },
                BlockWithLogs {
                    block_id: start_block_number + 1,
                    ..Default::default()
                },
                BlockWithLogs {
                    block_id: start_block_number + 2,
                    ..Default::default()
                },
            ];

            // Create a stream that yields the blocks with delays and then ends
            let stream = stream::iter(blocks).then(|block| async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                block
            });

            Ok(Box::pin(stream))
        }

        async fn get_logs_for_address(
            &self,
            address: Address,
            topics: Vec<B256>,
            from_block: u64,
            to_block: u64,
        ) -> blokli_chain_rpc::errors::Result<Vec<blokli_chain_rpc::Log>> {
            self.inner
                .get_logs_for_address(address, topics, from_block, to_block)
                .await
        }

        async fn get_safe_owners_and_threshold(
            &self,
            safe_address: Address,
            block: u64,
        ) -> blokli_chain_rpc::errors::Result<blokli_chain_rpc::SafeOwnersSnapshot> {
            self.inner.get_safe_owners_and_threshold(safe_address, block).await
        }

        async fn get_xdai_balance(&self, address: Address) -> blokli_chain_rpc::errors::Result<XDaiBalance> {
            self.inner.get_xdai_balance(address).await
        }

        async fn get_hopr_balance(&self, address: Address) -> blokli_chain_rpc::errors::Result<HoprBalance> {
            self.inner.get_hopr_balance(address).await
        }

        async fn get_xhopr_balance(&self, address: Address) -> blokli_chain_rpc::errors::Result<XHoprBalance> {
            self.inner.get_xhopr_balance(address).await
        }

        async fn get_hopr_allowance(
            &self,
            owner: Address,
            spender: Address,
        ) -> blokli_chain_rpc::errors::Result<HoprBalance> {
            self.inner.get_hopr_allowance(owner, spender).await
        }

        async fn get_transaction_count(&self, address: Address) -> blokli_chain_rpc::errors::Result<u64> {
            self.inner.get_transaction_count(address).await
        }

        async fn get_channel_closure_notice_period(&self) -> blokli_chain_rpc::errors::Result<Duration> {
            self.inner.get_channel_closure_notice_period().await
        }

        async fn get_hopr_module_from_safe(
            &self,
            safe_address: Address,
        ) -> blokli_chain_rpc::errors::Result<Option<Address>> {
            self.inner.get_hopr_module_from_safe(safe_address).await
        }
    }

    let requested_start_block = Arc::new(Mutex::new(None));
    let tracking_rpc = TrackingMockRpc {
        inner: MockRpcOperations::new(),
        requested_start_block: requested_start_block.clone(),
    };

    // Create contract addresses with some non-zero values
    let contract_addresses = ContractAddresses {
        token: Address::from([1; 20]),
        channels: Address::from([2; 20]),
        announcements: Address::from([3; 20]),
        module_implementation: Address::from([8; 20]),
        node_safe_migration: Address::from([9; 20]),
        node_safe_registry: Address::from([4; 20]),
        ticket_price_oracle: Address::from([5; 20]),
        winning_probability_oracle: Address::from([6; 20]),
        node_stake_factory: Address::from([7; 20]),
        xhopr_token: Address::from([10; 20]),
        curvy_aggregator: Address::default(),
        curvy_vault: Address::default(),
        curvy_portal_factory: Address::default(),
        curvy_shield_router: Address::default(),
        service_registry: Address::from([11; 20]),
    };

    // Create indexer state for subscriptions (must be created before handlers)
    let indexer_state = blokli_chain_indexer::IndexerState::new(1000, 10);

    // Create event handlers
    let handlers = ContractEventHandlers::new(
        contract_addresses,
        db.clone(),
        tracking_rpc.clone(),
        indexer_state.clone(),
        false,
    );

    // Initialize logs origin data using the proper contract addresses and topics
    let mut address_topics = vec![];
    for address in handlers.contract_addresses() {
        if address != handlers.contract_addresses_map().token {
            let topics = handlers.contract_address_topics(address);
            for topic in topics {
                address_topics.push((address, Hash::from(topic.0)));
            }
        }
    }
    db.ensure_logs_origin(address_topics).await?;

    // Configure indexer with specific start block
    let expected_start_block = 500u64;
    let indexer_config = IndexerConfig {
        start_block_number: expected_start_block,
        fast_sync: false,
        enable_logs_snapshot: false,
        enable_curvy_indexing: false,
        additional_node_stake_factories: vec![],
        logs_snapshot_url: None,
        logs_snapshot_sha256: None,
        data_directory: db_path.to_string_lossy().to_string(),
        event_bus_capacity: 1000,
        shutdown_signal_capacity: 10,
        safe_tx_prefetch: Default::default(),
        ..Default::default()
    };

    // Create and start indexer
    let indexer = Indexer::new(tracking_rpc, handlers, db, indexer_config, indexer_state).without_panic_on_completion();

    let indexer_handle = indexer.start().await?;

    // Wait for the indexer to start processing
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Check that the correct start block was requested
    let actual_start = *requested_start_block.lock().await;
    assert_eq!(
        actual_start,
        Some(expected_start_block),
        "Indexer should request logs starting from configured block"
    );

    // Cleanup
    indexer_handle.abort();

    Ok(())
}

#[tokio::test]
async fn test_channel_closure_grace_period_initialized_on_startup() -> anyhow::Result<()> {
    // This test verifies that when the indexer starts via pre_start(),
    // it fetches the channel closure grace period from the contract
    // and stores it in the database.

    // Setup temporary directory for database
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path();

    // Initialize database
    let db = BlokliDb::new_in_memory().await?;

    // Ensure singletons are created
    db.ensure_singletons().await?;

    // Verify grace period is initially None
    let initial_data = db.get_indexer_data(None).await?;
    assert!(
        initial_data.channel_closure_grace_period.is_none(),
        "Grace period should initially be None"
    );

    // Create mock RPC operations with a specific grace period value
    let expected_grace_period = Duration::from_secs(600); // 10 minutes
    let mock_rpc = MockRpcOperations {
        block_number: 2,
        hopr_balance: HoprBalance::from(1000u64),
        xhopr_balance: XHoprBalance::from(1000u64),
        xdai_balance: XDaiBalance::from(1000u64),
        channel_closure_notice_period: expected_grace_period,
    };

    // Create contract addresses
    let contract_addresses = ContractAddresses {
        token: Address::from([1; 20]),
        channels: Address::from([2; 20]),
        announcements: Address::from([3; 20]),
        module_implementation: Address::from([8; 20]),
        node_safe_migration: Address::from([9; 20]),
        node_safe_registry: Address::from([4; 20]),
        ticket_price_oracle: Address::from([5; 20]),
        winning_probability_oracle: Address::from([6; 20]),
        node_stake_factory: Address::from([7; 20]),
        xhopr_token: Address::from([10; 20]),
        curvy_aggregator: Address::default(),
        curvy_vault: Address::default(),
        curvy_portal_factory: Address::default(),
        curvy_shield_router: Address::default(),
        service_registry: Address::from([11; 20]),
    };

    // Create indexer state for subscriptions
    let indexer_state = blokli_chain_indexer::IndexerState::new(1000, 10);

    // Create event handlers
    let handlers = ContractEventHandlers::new(
        contract_addresses,
        db.clone(),
        mock_rpc.clone(),
        indexer_state.clone(),
        false,
    );

    // Initialize logs origin data
    let mut address_topics = vec![];
    for address in handlers.contract_addresses() {
        if address != handlers.contract_addresses_map().token {
            let topics = handlers.contract_address_topics(address);
            for topic in topics {
                address_topics.push((address, Hash::from(topic.0)));
            }
        }
    }
    db.ensure_logs_origin(address_topics).await?;

    // Configure indexer
    let indexer_config = IndexerConfig {
        start_block_number: 0,
        fast_sync: false,
        enable_logs_snapshot: false,
        enable_curvy_indexing: false,
        additional_node_stake_factories: vec![],
        logs_snapshot_url: None,
        logs_snapshot_sha256: None,
        data_directory: db_path.to_string_lossy().to_string(),
        event_bus_capacity: 1000,
        shutdown_signal_capacity: 10,
        safe_tx_prefetch: Default::default(),
        ..Default::default()
    };

    // Create indexer
    let indexer = Indexer::new(mock_rpc, handlers, db.clone(), indexer_config, indexer_state);

    // Call pre_start() which should initialize the grace period
    indexer.pre_start().await?;

    // Verify the grace period was fetched from contract and stored in database
    let updated_data = db.get_indexer_data(None).await?;
    assert_eq!(
        updated_data.channel_closure_grace_period,
        Some(expected_grace_period.as_secs()),
        "Grace period should be initialized from contract during pre_start"
    );

    Ok(())
}

/// The service registry must reach the RPC filter set: its address is monitored and it maps to the
/// ten registry topics the indexer stores.
#[tokio::test]
async fn test_service_registry_is_in_the_handler_filter_set() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;
    let service_registry = Address::from([11; 20]);

    let handlers = ContractEventHandlers::new(
        ContractAddresses {
            token: Address::from([1; 20]),
            channels: Address::from([2; 20]),
            announcements: Address::from([3; 20]),
            module_implementation: Address::from([8; 20]),
            node_safe_migration: Address::from([9; 20]),
            node_safe_registry: Address::from([4; 20]),
            ticket_price_oracle: Address::from([5; 20]),
            winning_probability_oracle: Address::from([6; 20]),
            node_stake_factory: Address::from([7; 20]),
            xhopr_token: Address::from([10; 20]),
            service_registry,
            curvy_aggregator: Address::from([11; 20]),
            curvy_vault: Address::from([12; 20]),
            curvy_portal_factory: Address::from([13; 20]),
            curvy_shield_router: Address::default(),
        },
        db,
        MockRpcOperations::new(),
        blokli_chain_indexer::IndexerState::new(1000, 10),
        false,
    );

    let addresses = handlers.contract_addresses();
    assert_eq!(addresses.len(), 8);
    assert!(addresses.contains(&service_registry));
    assert_eq!(handlers.contract_address_topics(service_registry).len(), 10);

    Ok(())
}

/// A network without the registry carries the zero address for it. Filtering `eth_getLogs` on the
/// null address is meaningless and expensive, so the address is left out of the set entirely.
#[tokio::test]
async fn test_zero_service_registry_is_not_monitored() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;

    let handlers = ContractEventHandlers::new(
        ContractAddresses {
            token: Address::from([1; 20]),
            channels: Address::from([2; 20]),
            announcements: Address::from([3; 20]),
            module_implementation: Address::from([8; 20]),
            node_safe_migration: Address::from([9; 20]),
            node_safe_registry: Address::from([4; 20]),
            ticket_price_oracle: Address::from([5; 20]),
            winning_probability_oracle: Address::from([6; 20]),
            node_stake_factory: Address::from([7; 20]),
            xhopr_token: Address::from([10; 20]),
            service_registry: Address::default(),
            curvy_aggregator: Address::from([11; 20]),
            curvy_vault: Address::from([12; 20]),
            curvy_portal_factory: Address::from([13; 20]),
            curvy_shield_router: Address::default(),
        },
        db,
        MockRpcOperations::new(),
        blokli_chain_indexer::IndexerState::new(1000, 10),
        false,
    );

    let addresses = handlers.contract_addresses();
    assert_eq!(addresses.len(), 7);
    assert!(!addresses.contains(&Address::default()));

    Ok(())
}
