//! Crate containing the API object for chain operations used by the HOPRd node.

pub mod broadcast_error;
pub mod errors;
pub mod fee_recommendation;
pub mod hopr_action;
pub mod hopr_policy;
pub mod metrics;
pub(crate) mod revert_decoder;
pub mod rpc_adapter;
pub mod safe_execution;
pub mod transaction_executor;
pub mod transaction_monitor;
pub mod transaction_policy;
pub mod transaction_store;

use std::{collections::HashMap, sync::Arc, time::Duration};

use blokli_chain_indexer::{IndexerConfig, IndexerState, block::Indexer, handlers::ContractEventHandlers};
use blokli_chain_rpc::{
    HoprIndexerRpcOperations, HoprRpcOperations,
    client::{DefaultRetryPolicy, InstrumentedRetryBackoffLayer, MetricsLayer},
    head::resolve_head_ws_url,
    rate_limit::{RateLimitLayer, resolve_max_requests_per_sec},
    rpc::{RpcOperations, RpcOperationsConfig},
    transport::ReqwestClient,
};
use blokli_chain_types::{ChainConfig, ContractAddresses};
use blokli_db::BlokliDbAllOperations;
use futures::future::{AbortHandle, abortable};
use hopr_bindings::exports::alloy::{
    providers::Provider,
    rpc::client::ClientBuilder,
    transports::http::{Http, ReqwestTransport},
};
pub use hopr_types::internal::channels::ChannelEntry;
use hopr_types::internal::{
    account::AccountEntry, // channels::CorruptedChannelEntry,
    prelude::ChannelDirection,
    tickets::WinningProbability,
};
use hopr_types::primitive::{
    prelude::{Address, Balance, Currency, HoprBalance, U256, WxHOPR, XDai, XHOPR},
    traits::IntoEndian,
};
use tracing::{info, warn};
use url::Url;

use crate::{
    errors::{BlokliChainError, Result},
    hopr_action::HoprContracts,
    hopr_policy::{DbHoprChainState, HoprPolicy},
    rpc_adapter::RpcAdapter,
    safe_execution::DbSafeAddressChecker,
    transaction_executor::{RawTransactionExecutor, RawTransactionExecutorConfig},
    transaction_monitor::{TransactionMonitor, TransactionMonitorConfig},
    transaction_policy::{TransactionPolicy, network_transaction_filter},
    transaction_store::TransactionStore,
};

pub type DefaultHttpRequestor = blokli_chain_rpc::transport::ReqwestClient;

fn parse_rpc_url(url: &str) -> Result<Url> {
    Url::parse(url).map_err(|e| BlokliChainError::Configuration(format!("failed to parse RPC URL: {e}")))
}

fn build_transport_client(url: &str) -> Result<Http<ReqwestClient>> {
    let parsed_url = parse_rpc_url(url)?;
    Ok(ReqwestTransport::new(parsed_url))
}

#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum BlokliChainProcess {
    Indexer,
    TransactionMonitor,
}

/// Represents all chain interactions exported to be used in the hopr-lib
///
/// NOTE: instead of creating a unified interface the [BlokliChain] exports
/// some functionality (e.g. the [ChainActions] as a referentially used)
/// object. This behavior will be refactored and hidden behind a trait
/// in the future implementations.
#[derive(Debug, Clone)]
pub struct BlokliChain<T: BlokliDbAllOperations + Send + Sync + Clone + std::fmt::Debug> {
    contract_addresses: ContractAddresses,
    indexer_cfg: IndexerConfig,
    indexer_state: IndexerState,
    db: T,
    rpc_operations: RpcOperations<DefaultHttpRequestor>,
    transaction_executor: Arc<RawTransactionExecutor<RpcAdapter<DefaultHttpRequestor>>>,
    transaction_store: Arc<TransactionStore>,
    transaction_monitor: Arc<TransactionMonitor<RpcAdapter<DefaultHttpRequestor>, DbSafeAddressChecker<T>>>,
}

impl<T: BlokliDbAllOperations + Send + Sync + Clone + std::fmt::Debug + 'static> BlokliChain<T> {
    pub async fn new(
        db: T,
        chain_config: ChainConfig,
        mut contract_addresses: ContractAddresses,
        indexer_cfg: IndexerConfig,
        rpc_url: String,
        transaction_executor_config: RawTransactionExecutorConfig,
        transaction_monitor_config: TransactionMonitorConfig,
    ) -> Result<Self> {
        if indexer_cfg.enable_curvy_indexing && contract_addresses.curvy_aggregator == Address::default() {
            return Err(BlokliChainError::Configuration(
                "Curvy indexing is enabled but the Curvy Aggregator address is not configured".to_string(),
            ));
        }
        transaction_monitor_config
            .validate()
            .map_err(BlokliChainError::Configuration)?;
        // TODO(#7140): replace this DefaultRetryPolicy with a custom one that computes backoff with the number of
        // retries
        let rpc_http_retry_policy = DefaultRetryPolicy {
            retryable_json_rpc_errors: chain_config.retryable_json_rpc_errors.clone(),
            ..DefaultRetryPolicy::default()
        };

        // None applies the default rate, Some(0) means unlimited and Some(n) is a hard cap of n requests per second.
        // The same value feeds the rate limiter and, as a compute-unit budget, the retry backoff. The latter divides
        // by it, so "unlimited" is passed on as u64::MAX.
        let max_requests_per_sec = resolve_max_requests_per_sec(chain_config.max_requests_per_sec);
        let retry_compute_units_per_sec: u64 = max_requests_per_sec.map_or(u64::MAX, |rate| u64::from(rate.get()));

        let parsed_rpc_url = parse_rpc_url(&rpc_url)?;
        let (head_ws_url, head_ws_url_derived) = match resolve_head_ws_url(
            &parsed_rpc_url,
            indexer_cfg.head_ws_url.as_ref(),
            indexer_cfg.head_subscription,
        ) {
            Ok(Some((url, derived))) => (Some(url), derived),
            Ok(None) => (None, false),
            Err(error) => {
                warn!(%error, "cannot derive a WebSocket head source URL, using polling");
                (None, false)
            }
        };

        let rpc_cfg = RpcOperationsConfig {
            chain_id: chain_config.chain_id,
            contract_addrs: contract_addresses,
            expected_block_time: Duration::from_secs(chain_config.expected_block_time),
            tx_polling_interval: Duration::from_millis(chain_config.tx_polling_interval),
            finality: chain_config.confirmations as u32,
            confirmation_depth: indexer_cfg.confirmation_depth,
            confirmation_mode: indexer_cfg.confirmation_mode,
            max_safe_gap: indexer_cfg.max_safe_gap,
            head_poll_interval: indexer_cfg.head_poll_interval,
            head_ws_url,
            head_ws_url_derived,
            max_block_range_fetch_size: chain_config.max_block_range as u64,
            log_block_range_reprobe_interval: chain_config.block_range_reprobe_interval as u64,
            max_logs_filter_values: chain_config.max_logs_filter_values,
            max_indexer_loop_failures: chain_config.max_indexer_loop_failures,
            ..Default::default()
        };

        // --- Configs done ---

        let transport_client = build_transport_client(&rpc_url)?;

        let rpc_client = ClientBuilder::default()
            .layer(InstrumentedRetryBackoffLayer::new_with_policy(
                2,
                100,
                retry_compute_units_per_sec,
                rpc_http_retry_policy,
            ))
            // Inside the retry layer so that every attempt, including retries, consumes a token.
            .layer(RateLimitLayer::new(max_requests_per_sec))
            .layer(MetricsLayer)
            .transport(transport_client.clone(), transport_client.guess_local());

        let requestor = DefaultHttpRequestor::new();

        // Build RPC operations
        let mut rpc_operations = RpcOperations::new(rpc_client, requestor, rpc_cfg, None)?;
        if indexer_cfg.enable_curvy_indexing {
            contract_addresses = rpc_operations.resolve_curvy_contract_addresses().await?;
        }

        // Create IndexerState for coordinating block processing with subscriptions
        let indexer_state = IndexerState::new(indexer_cfg.event_bus_capacity, indexer_cfg.shutdown_signal_capacity);
        // The API serves readiness before the indexer starts, so load a persisted verification halt now.
        if db.verification_failed_at().await?.is_some() {
            indexer_state.mark_verification_failed();
        }

        // Build transaction submission infrastructure
        let transaction_store = Arc::new(TransactionStore::new());
        // The transaction allow-set is a property of the network, derived from its contract addresses and chain.
        let transaction_policy = Arc::new(TransactionPolicy::Whitelist(network_transaction_filter(
            &contract_addresses,
            chain_config.chain_id,
        )));
        let rpc_adapter = Arc::new(RpcAdapter::new(rpc_operations.clone()).with_fee_policy(
            transaction_monitor_config.gas_multiplier,
            transaction_monitor_config.gas_fee_policy,
        ));

        let safe_checker = Arc::new(DbSafeAddressChecker::new(db.clone()));

        // The HOPR-aware policy reads indexed chain state, so it is only meaningful once the database is available
        let hopr_policy = transaction_executor_config.hopr_policy.enabled.then(|| {
            Arc::new(HoprPolicy::new(
                Arc::new(DbHoprChainState::new(db.clone())),
                transaction_store.clone(),
                transaction_executor_config.hopr_policy.clone(),
                HoprContracts {
                    token: contract_addresses.token,
                    channels: contract_addresses.channels,
                    announcements: contract_addresses.announcements,
                },
            ))
        });

        let mut transaction_executor = RawTransactionExecutor::with_shared_dependencies(
            rpc_adapter.clone(),
            transaction_store.clone(),
            transaction_policy,
            transaction_executor_config,
        )
        .with_safe_enrichment(rpc_adapter.clone(), safe_checker.clone());

        if let Some(policy) = hopr_policy {
            transaction_executor = transaction_executor.with_hopr_policy(policy);
        }

        let transaction_executor = Arc::new(transaction_executor);

        let transaction_monitor = Arc::new(TransactionMonitor::new(
            transaction_store.clone(),
            (*rpc_adapter).clone(),
            transaction_monitor_config,
            Some(safe_checker),
        ));

        Ok(Self {
            contract_addresses,
            indexer_cfg,
            indexer_state,
            db,
            rpc_operations,
            transaction_executor,
            transaction_store,
            transaction_monitor,
        })
    }

    /// Verify that the RPC endpoint supports required capabilities.
    ///
    /// Fetches the latest block, picks a real transaction hash from it, and
    /// attempts to trace it with `debug_traceTransaction`. If the trace
    /// succeeds, the RPC supports debug tracing. If it fails, startup aborts
    /// with a clear error.
    ///
    /// Walks backwards up to 64 blocks to find a block with transactions.
    pub async fn verify_rpc_capabilities(&self) -> Result<()> {
        info!("Verifying RPC debug tracing support...");

        let latest_block = self.rpc_operations.provider.get_block_number().await.map_err(|e| {
            BlokliChainError::Configuration(format!(
                "Failed to query latest block number during RPC capability check: {e}"
            ))
        })?;

        let mut probe_tx_hash = None;
        for offset in 0..64u64 {
            let block_num = latest_block.saturating_sub(offset);
            if let Ok(Some(block)) = self.rpc_operations.provider.get_block_by_number(block_num.into()).await {
                if let Some(tx_hash) = block.transactions.hashes().next() {
                    probe_tx_hash = Some(tx_hash);
                    break;
                }
            }
            if block_num == 0 {
                break;
            }
        }

        let Some(tx_hash) = probe_tx_hash else {
            info!(
                "No transactions found in the last 64 blocks; debug_traceTransaction support could not be verified. \
                 Revert reason extraction may fail if the RPC does not support debug tracing."
            );
            return Ok(());
        };

        let params = serde_json::json!([
            format!("{tx_hash:#x}"),
            { "tracer": "callTracer", "tracerConfig": { "onlyTopCall": true } }
        ]);

        self.rpc_operations
            .provider
            .raw_request::<_, serde_json::Value>("debug_traceTransaction".into(), params)
            .await
            .map_err(|e| {
                BlokliChainError::Configuration(format!(
                    "RPC does not support debug_traceTransaction: {e}. Blokli requires an RPC endpoint with debug \
                     tracing enabled (e.g., Nethermind/Erigon with debug API). Revert reason extraction for Safe \
                     transactions depends on this capability."
                ))
            })?;

        let traced_tx_hash = format!("{tx_hash:#x}");
        info!(tx_hash = %traced_tx_hash, "RPC debug tracing support verified");
        Ok(())
    }

    /// Execute all processes of the [`BlokliChain`] object.
    ///
    /// This method will spawn the [`BlokliChainProcess::Indexer`] and
    /// [`BlokliChainProcess::TransactionMonitor`] processes and return join handles to the calling
    /// function.
    pub async fn start(&self) -> errors::Result<HashMap<BlokliChainProcess, AbortHandle>> {
        let mut processes: HashMap<BlokliChainProcess, AbortHandle> = HashMap::new();

        let (transaction_monitor_process, transaction_monitor_abort_handle) =
            abortable(self.transaction_monitor.clone().start());
        let _transaction_monitor_task = tokio::spawn(transaction_monitor_process);
        processes.insert(BlokliChainProcess::TransactionMonitor, transaction_monitor_abort_handle);
        processes.insert(
            BlokliChainProcess::Indexer,
            Indexer::new(
                self.rpc_operations.clone(),
                ContractEventHandlers::new(
                    self.contract_addresses,
                    self.db.clone(),
                    self.rpc_operations.clone(),
                    self.indexer_state.clone(),
                    self.indexer_cfg.enable_curvy_indexing,
                ),
                self.db.clone(),
                self.indexer_cfg.clone(),
                self.indexer_state.clone(),
            )
            .start()
            .await?,
        );
        Ok(processes)
    }

    pub fn indexer_state(&self) -> IndexerState {
        self.indexer_state.clone()
    }

    pub const fn contract_addresses(&self) -> ContractAddresses {
        self.contract_addresses
    }

    pub fn db(&self) -> &T {
        &self.db
    }

    pub fn transaction_executor(&self) -> Arc<RawTransactionExecutor<RpcAdapter<DefaultHttpRequestor>>> {
        self.transaction_executor.clone()
    }

    pub fn transaction_store(&self) -> Arc<TransactionStore> {
        self.transaction_store.clone()
    }

    pub async fn accounts_announced_on_chain(&self) -> errors::Result<Vec<AccountEntry>> {
        Ok(self.db.get_accounts(None, true).await?)
    }

    pub async fn channel(&self, src: &Address, dest: &Address) -> errors::Result<ChannelEntry> {
        self.db
            .get_channel_by_parties(None, src, dest)
            .await
            .map_err(BlokliChainError::from)
            .and_then(|v| {
                v.ok_or(errors::BlokliChainError::Api(format!(
                    "Channel entry not available {src}-{dest}"
                )))
            })
    }

    pub async fn channels_from(&self, src: &Address) -> errors::Result<Vec<ChannelEntry>> {
        Ok(self.db.get_channels_via(None, ChannelDirection::Outgoing, src).await?)
    }

    pub async fn channels_to(&self, dest: &Address) -> errors::Result<Vec<ChannelEntry>> {
        Ok(self.db.get_channels_via(None, ChannelDirection::Incoming, dest).await?)
    }

    pub async fn all_channels(&self) -> errors::Result<Vec<ChannelEntry>> {
        Ok(self.db.get_all_channels(None).await?)
    }

    // TODO: Refactor to use channel.corrupted_state field
    // pub async fn corrupted_channels(&self) -> errors::Result<Vec<CorruptedChannelEntry>> {
    //     Ok(self.db.get_all_corrupted_channels(None).await?)
    // }

    pub async fn ticket_price(&self) -> errors::Result<Option<HoprBalance>> {
        Ok(self.db.get_indexer_data(None).await?.ticket_price)
    }

    pub fn rpc(&self) -> &RpcOperations<DefaultHttpRequestor> {
        &self.rpc_operations
    }

    /// Retrieves the balance of the specified address for the given currency.
    ///
    /// This method queries the on-chain balance of the provided address for the specified currency.
    /// It supports querying balances for XDai, WxHOPR, and XHOPR currencies. If the currency is unsupported,
    /// an error is returned.
    ///
    /// # Arguments
    /// * `address` - The address whose balance is to be retrieved.
    ///
    /// # Returns
    /// * `Result<Balance<C>>` - The balance of the specified address for the given currency, or an error if the query
    ///   fails.
    pub async fn get_safe_balance<C: Currency + Send>(&self, safe_address: Address) -> errors::Result<Balance<C>> {
        let bal = if C::is::<XDai>() {
            self.rpc_operations.get_xdai_balance(safe_address).await?.to_be_bytes()
        } else if C::is::<WxHOPR>() {
            self.rpc_operations.get_hopr_balance(safe_address).await?.to_be_bytes()
        } else if C::is::<XHOPR>() {
            self.rpc_operations.get_xhopr_balance(safe_address).await?.to_be_bytes()
        } else {
            return Err(BlokliChainError::Api("unsupported currency".into()));
        };

        Ok(Balance::<C>::from(U256::from_be_bytes(bal)))
    }

    /// Retrieves the HOPR token allowance granted by the safe address to the channels contract.
    ///
    /// This method queries the on-chain HOPR token contract to determine how many tokens
    /// the safe address has approved the channels contract to spend on its behalf.
    ///
    /// # Returns
    /// * `Result<HoprBalance>` - The current allowance amount, or an error if the query fails
    pub async fn get_safe_hopr_allowance(&self, safe_address: Address) -> Result<HoprBalance> {
        Ok(self
            .rpc_operations
            .get_hopr_allowance(safe_address, self.contract_addresses.channels)
            .await?)
    }

    pub async fn get_channel_closure_notice_period(&self) -> errors::Result<Duration> {
        Ok(self.rpc_operations.get_channel_closure_notice_period().await?)
    }

    pub async fn get_minimum_winning_probability(&self) -> errors::Result<WinningProbability> {
        Ok(self.rpc_operations.get_minimum_network_winning_probability().await?)
    }

    pub async fn get_minimum_ticket_price(&self) -> errors::Result<HoprBalance> {
        Ok(self.rpc_operations.get_minimum_network_ticket_price().await?)
    }
}
