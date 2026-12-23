//! This crate contains types and traits that ensure correct interfacing with Ethereum RPC providers.
//!
//! The most important trait is [HoprRpcOperations] which allows to send arbitrary on-chain transactions
//! and also to perform the selection of HOPR-related smart contract operations.
//! Secondly, the [HoprIndexerRpcOperations] is a trait that contains all operations required by the
//! Indexer to subscribe to the block with logs from the chain.
//!
//! Both of these traits implemented and realized via the [RpcOperations](rpc::RpcOperations) type,
//! so this represents the main entry point to all RPC related operations.

extern crate core;

use std::{
    cmp::Ordering,
    collections::BTreeSet,
    fmt::{Display, Formatter},
    pin::Pin,
    time::Duration,
};

use async_trait::async_trait;
use blokli_chain_types::AlloyAddressExt;
use errors::LogConversionError;
use futures::Stream;
use hopr_bindings::exports::alloy::{
    primitives::{Address as AlloyAddress, B256},
    providers::PendingTransaction,
    rpc::types::{Filter, Log as AlloyLog, RawLog, TransactionRequest},
};
use hopr_types::{crypto::types::Hash, internal::prelude::WinningProbability, primitive::prelude::*};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    RetryAction::NoRetry,
    errors::{Result, RpcError},
    tip::ChainTip,
};

pub mod client;
pub mod errors;
pub mod head;
pub mod indexer;
pub mod rate_limit;
pub mod rpc;
pub mod tip;
pub mod transport;

#[cfg(feature = "runtime-tokio")]
pub use crate::transport::ReqwestClient;

/// A type containing selected fields from  the `eth_getLogs` RPC calls.
///
/// This is further restricted to already mined blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Log {
    /// Contract address
    pub address: Address,
    /// Topics
    pub topics: Vec<Hash>,
    /// Raw log data
    pub data: Box<[u8]>,
    /// Transaction index
    pub tx_index: u64,
    /// Corresponding block number
    pub block_number: u64,
    /// Corresponding block hash
    pub block_hash: Hash,
    /// Corresponding transaction hash
    pub tx_hash: Hash,
    /// Log index
    pub log_index: U256,
    /// Removed flag
    pub removed: bool,
}

impl TryFrom<AlloyLog> for Log {
    type Error = LogConversionError;

    fn try_from(value: AlloyLog) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            address: value.address().to_hopr_address(),
            topics: value.topics().iter().map(|t| Hash::from(t.0)).collect(),
            data: Box::from(value.data().data.as_ref()),
            tx_index: value
                .transaction_index
                .ok_or(LogConversionError::MissingTransactionIndex)?,
            block_number: value.block_number.ok_or(LogConversionError::MissingBlockNumber)?,
            block_hash: value.block_hash.ok_or(LogConversionError::MissingBlockHash)?.0.into(),
            log_index: value.log_index.ok_or(LogConversionError::MissingLogIndex)?.into(),
            tx_hash: value
                .transaction_hash
                .ok_or(LogConversionError::MissingTransactionHash)?
                .0
                .into(),
            removed: value.removed,
        })
    }
}

impl From<Log> for RawLog {
    fn from(value: Log) -> Self {
        RawLog {
            address: AlloyAddress::from_hopr_address(value.address),
            topics: value.topics.into_iter().map(|h| B256::from_slice(h.as_ref())).collect(),
            data: value.data.into(),
        }
    }
}

impl From<SerializableLog> for Log {
    fn from(value: SerializableLog) -> Self {
        let topics = value
            .topics
            .into_iter()
            .map(|topic| topic.into())
            .collect::<Vec<Hash>>();

        Self {
            address: value.address,
            topics,
            data: value.data.into_boxed_slice(),
            tx_index: value.tx_index,
            block_number: value.block_number,
            block_hash: value.block_hash.into(),
            log_index: value.log_index.into(),
            tx_hash: value.tx_hash.into(),
            removed: value.removed,
        }
    }
}

impl From<Log> for SerializableLog {
    fn from(value: Log) -> Self {
        SerializableLog {
            address: value.address,
            topics: value.topics.into_iter().map(|t| t.into()).collect(),
            data: value.data.into_vec(),
            tx_index: value.tx_index,
            block_number: value.block_number,
            block_hash: value.block_hash.into(),
            tx_hash: value.tx_hash.into(),
            log_index: value.log_index.as_u64(),
            removed: value.removed,
            // These fields stay empty for logs coming from the chain and will be populated by the
            // indexer when processing the log.
            processed: None,
            processed_at: None,
            checksum: None,
        }
    }
}

impl Display for Log {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "log #{} in tx #{} in block #{} of address {} with {} topics",
            self.log_index,
            self.tx_index,
            self.block_number,
            self.address,
            self.topics.len()
        )
    }
}

impl Ord for Log {
    fn cmp(&self, other: &Self) -> Ordering {
        let blocks = self.block_number.cmp(&other.block_number);
        if blocks == Ordering::Equal {
            let tx_indices = self.tx_index.cmp(&other.tx_index);
            if tx_indices == Ordering::Equal {
                self.log_index.cmp(&other.log_index)
            } else {
                tx_indices
            }
        } else {
            blocks
        }
    }
}

impl PartialOrd<Self> for Log {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Represents a set of categorized blockchain log filters for optimized indexer performance.
///
/// This structure organizes filters into different categories to enable selective log
/// processing based on the indexer's operational state. During initial synchronization,
/// the indexer uses `no_token` filters to exclude irrelevant token events, significantly
/// reducing processing time and storage requirements. During normal operation, it uses
/// `all` filters for complete event coverage.
///
/// The `token` filters specifically target token-related events for the node's safe address.
#[derive(Debug, Clone, Default)]
pub struct FilterSet {
    /// holds all filters for the indexer
    pub all: Vec<Filter>,
    /// holds only the token contract related filters
    pub token: Vec<Filter>,
    /// holds only filters not related to the token contract
    pub no_token: Vec<Filter>,
}

/// Indicates what retry action should be taken, as result of a `RetryPolicy` implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAction {
    /// Request should not be retried
    NoRetry,
    /// Request should be retried after the given duration has elapsed.
    RetryAfter(Duration),
}

/// Simple retry policy trait
pub trait RetryPolicy<E> {
    /// Indicates whether a client should retry the request given the last error, the one-based number
    /// of the retry being considered, and the request's position among requests currently in their
    /// retry phase.
    fn is_retryable_error(&self, _err: &E, _retry_number: u32, _retry_queue_size: u32) -> RetryAction {
        NoRetry
    }
}

/// Common configuration for all native `HttpPostRequestor`s
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, smart_default::SmartDefault)]
pub struct HttpPostRequestorConfig {
    /// Timeout for HTTP POST request
    ///
    /// Defaults to 30 seconds.
    #[default(Duration::from_secs(30))]
    pub http_request_timeout: Duration,

    /// Maximum number of HTTP redirects to follow
    ///
    /// Defaults to 3
    #[default(3)]
    pub max_redirects: u8,

    /// Maximum number of requests per second.
    ///
    /// Not read by the shared RPC client: its request rate is enforced by
    /// [`rate_limit::RateLimitLayer`], built from `ChainConfig::max_requests_per_sec`.
    /// Defaults to 10
    #[default(Some(10))]
    pub max_requests_per_sec: Option<u32>,
}

/// Represents the on-chain status for the Node Safe module.
#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub struct NodeSafeModuleStatus {
    pub is_node_included_in_module: bool,
    pub is_module_enabled_in_safe: bool,
    pub is_safe_owner_of_module: bool,
}

impl NodeSafeModuleStatus {
    /// Determines if the node passes all status checks.
    pub fn should_pass(&self) -> bool {
        self.is_node_included_in_module && self.is_module_enabled_in_safe && self.is_safe_owner_of_module
    }
}

/// Raw fee market snapshot, in wei.
///
/// Derived from `eth_feeHistory`, or from the latest block and a node tip estimate when that method is unavailable.
#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub struct FeeHistorySnapshot {
    /// Base fee per gas of the next block as derived by the node, or the latest block's when read without fee history.
    pub next_base_fee_per_gas: u128,
    /// Median over the recent blocks of the per-block median priority fee per gas.
    pub median_priority_fee_per_gas: u128,
}

/// Current Curvy Aggregator state returned by typed RPC operations.
#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub struct CurvyAggregatorState {
    pub notes_tree_root: [u8; 32],
    pub notes_batch_index: [u8; 32],
    pub nullifiers_batch_index: [u8; 32],
    pub note_index: [u8; 32],
}

/// Curvy Aggregator fee configuration required to build a valid aggregation proof.
///
/// The aggregation-side counterpart to [`CurvyGasFees`]: the protocol fee rate, the
/// root of the per-token commitment gas-fee tree, and the BabyJubJub public key the
/// circuit constrains the fee note's owner to.
#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub struct CurvyAggregatorFees {
    /// `protocolFeePerThousand()` — parts per thousand.
    pub protocol_fee_per_thousand: [u8; 32],
    /// `commitmentFeeRoot()` — root of the depth-6 per-token gas-fee tree.
    pub commitment_fee_root: [u8; 32],
    /// `feeNotePublicKey(0)` and `feeNotePublicKey(1)`.
    pub fee_note_public_key: [[u8; 32]; 2],
}

/// Curvy per-token gas fee values returned by the Vault.
#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub struct CurvyGasFees {
    pub token_id: [u8; 32],
    pub portal_deployment: [u8; 32],
    pub pending_note_commitment: [u8; 32],
    pub withdrawal: [u8; 32],
}

/// Curvy Vault token metadata returned by typed RPC operations.
#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub struct CurvyVaultToken {
    pub token_address: Address,
    pub gas_fees: CurvyGasFees,
}

/// Trait defining a general set of operations an RPC provider
/// must provide to the HOPR node.
#[async_trait]
pub trait HoprRpcOperations {
    /// Retrieves the timestamp from the given block number.
    async fn get_timestamp(&self, block_number: u64) -> Result<Option<u64>>;

    /// Calculates the predicted module address for a Safe deployment.
    ///
    /// Calls the HoprNodeStakeFactory.predictModuleAddress_1 function to compute
    /// the deterministic CREATE2 address for a HOPR node management module.
    ///
    /// # Arguments
    /// * `owner` - The Safe owner's address
    /// * `nonce` - Safe deployment nonce
    /// * `safe_address` - The Safe contract address
    ///
    /// # Returns
    /// * `Ok(Address)` - The predicted module address
    /// * `Err(RpcError)` - If the RPC call fails
    async fn calculate_module_address(&self, owner: Address, nonce: u64, safe_address: Address) -> Result<Address>;

    /// Retrieves the minimum incoming ticket winning probability by directly
    /// calling the network's winning probability oracle.
    async fn get_minimum_network_winning_probability(&self) -> Result<WinningProbability>;

    /// Retrieves the minimum ticket prices by directly calling the network's
    /// ticket price oracle.
    async fn get_minimum_network_ticket_price(&self) -> Result<HoprBalance>;

    /// Retrieves the safe address of the given node address from the registry.
    async fn get_safe_from_node_safe_registry(&self, node: Address) -> Result<Address>;

    /// Resolves a node against an explicitly selected NodeSafeRegistry contract.
    async fn get_safe_from_node_safe_registry_at(&self, registry: Address, node: Address) -> Result<Address>;

    /// Retrieves the current network gas price estimate (wei) for legacy transactions.
    async fn get_gas_price(&self) -> Result<u128>;

    /// Reads a fee snapshot without `eth_feeHistory`, for nodes that do not serve it.
    ///
    /// The base fee is the latest block's, the tip is `eth_maxPriorityFeePerGas` or, when that is unavailable,
    /// `eth_gasPrice` minus the base fee.
    async fn get_node_fee_snapshot(&self) -> Result<FeeHistorySnapshot>;

    /// Reads the next-block base fee and the recent median priority fee from `eth_feeHistory`.
    async fn get_fee_history_snapshot(&self) -> Result<FeeHistorySnapshot>;

    /// Retrieves the current notes root and dense indices from the Curvy Aggregator.
    async fn get_curvy_aggregator_state(&self) -> Result<CurvyAggregatorState>;

    /// Retrieves the raw status for a Curvy note identifier.
    async fn get_curvy_note_status(&self, note_id: [u8; 32]) -> Result<u8>;

    /// Checks whether a Curvy notes root is currently accepted.
    async fn is_curvy_notes_root_valid(&self, root: [u8; 32]) -> Result<bool>;

    /// Checks whether a Curvy nullifier is already spent.
    async fn is_curvy_nullifier_spent(&self, nullifier: [u8; 32]) -> Result<bool>;

    /// Retrieves protocol-level deposit and withdrawal fees from the Curvy Vault.
    async fn get_curvy_vault_fees(&self) -> Result<([u8; 32], [u8; 32])>;

    /// Retrieves the Curvy Aggregator's fee configuration.
    async fn get_curvy_aggregator_fees(&self) -> Result<CurvyAggregatorFees>;

    /// Retrieves the number of tokens registered in the Curvy Vault.
    async fn get_curvy_vault_token_count(&self) -> Result<[u8; 32]>;

    /// Retrieves a Curvy Vault token and its configured gas fees.
    ///
    /// `None` means the token id is not registered. Transport and undecodable
    /// contract failures remain errors.
    async fn get_curvy_vault_token(&self, token_id: [u8; 32]) -> Result<Option<CurvyVaultToken>>;

    /// Derives a Curvy entry portal address.
    async fn derive_curvy_entry_portal_address(&self, owner_hash: [u8; 32], recovery: Address) -> Result<Address>;

    /// Derives a Curvy exit portal address.
    async fn derive_curvy_exit_portal_address(
        &self,
        exit_address: Address,
        exit_chain_id: [u8; 32],
        recovery: Address,
    ) -> Result<Address>;

    /// Checks whether a portal is registered with the Curvy PortalFactory.
    async fn is_curvy_portal_registered(&self, portal_address: Address) -> Result<bool>;

    /// Sends transaction to the RPC provider, does not await confirmation.
    async fn send_transaction(&self, tx: TransactionRequest) -> Result<PendingTransaction>;

    /// Sends transaction to the RPC provider, awaits confirmation.
    async fn send_transaction_with_confirm(&self, tx: TransactionRequest) -> Result<Hash>;
}

/// Structure containing filtered logs that all belong to the same block.
#[derive(Debug, Clone, Default)]
pub struct BlockWithLogs {
    /// Block number
    pub block_id: u64,
    /// Filtered logs belonging to this block.
    pub logs: BTreeSet<SerializableLog>,
}

impl Display for BlockWithLogs {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "block #{} with {} logs", self.block_id, self.logs.len())
    }
}

impl BlockWithLogs {
    /// Returns `true` if no logs are contained within this block.
    pub fn is_empty(&self) -> bool {
        self.logs.is_empty()
    }

    /// Returns the number of logs within this block.
    pub fn len(&self) -> usize {
        self.logs.len()
    }
}

/// Owners and threshold of a Safe as read from the chain at a specific block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafeOwnersSnapshot {
    /// Current owners of the Safe (`getOwners()`).
    pub owners: Vec<Address>,
    /// Current signature threshold of the Safe (`getThreshold()`).
    pub threshold: u64,
}

/// Trait with RPC provider functionality required by the Indexer.
#[async_trait]
pub trait HoprIndexerRpcOperations {
    /// Retrieves the latest block number.
    async fn block_number(&self) -> Result<u64>;

    /// Returns the hash of the block at `block`, or `None` if the endpoint does not have the block.
    async fn block_hash(&self, block: u64) -> Result<Option<Hash>>;

    /// Last published confirmed height. The tracker does not refresh.
    fn cached_confirmed_block(&self) -> Option<u64> {
        None
    }

    /// Timestamp of a recently observed header. There is no network lookup.
    fn cached_header_timestamp(&self, _block: u64) -> Option<u64> {
        None
    }

    /// Get transaction sender (from address) by transaction hash
    ///
    /// Used to determine the chain_key when processing
    /// NewHoprNodeStakeModuleForSafe events, where the transaction
    /// sender is the account owner.
    ///
    /// Retrieves the sender address (chain key) of a transaction from the blockchain.
    ///
    /// # Security Model
    ///
    /// This method trusts the RPC provider's response because the transaction sender
    /// is cryptographically secured by Ethereum consensus:
    /// - Transaction signatures are verified by all Ethereum nodes
    /// - Only successfully mined transactions can be queried
    /// - The sender address is recovered from the transaction's ECDSA signature
    /// - The RPC provider is trusted infrastructure (same trust model as block data)
    ///
    /// Therefore, the sender address returned by this method is as secure as any
    /// other blockchain data retrieved from the RPC provider.
    ///
    /// # Arguments
    /// * `tx_hash` - Transaction hash from log
    ///
    /// # Returns
    /// Address of transaction sender (from field)
    async fn get_transaction_sender(&self, tx_hash: Hash) -> Result<Address>;

    /// Retrieves the fully encoded signed transaction bytes for a given transaction hash.
    ///
    /// This is used by indexer-side Safe failure handling to decode the original
    /// outer module transaction and determine which inner HOPR action rejected.
    async fn get_transaction_bytes(&self, tx_hash: Hash) -> Result<Vec<u8>>;

    /// Retrieves the encoded signed transaction bytes for several transaction hashes at once.
    ///
    /// Returns exactly one result per input hash, in the same order, so a single missing or
    /// malformed transaction does not discard the successfully retrieved ones.
    ///
    /// The default implementation simply issues one [`Self::get_transaction_bytes`] request per
    /// hash. Implementations backed by a JSON-RPC provider should override it to send the lookups
    /// as one batched request, which saves a round-trip per hash on high-latency endpoints.
    ///
    /// # Arguments
    ///
    /// * `tx_hashes` - The transaction hashes to look up. An empty slice yields an empty result.
    ///
    /// # Returns
    ///
    /// One [`Result`] per input hash, in input order. A hash that is not found yields
    /// `Err(RpcError::TransactionNotFound)` without affecting the others.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// # async fn example(rpc: &impl HoprIndexerRpcOperations, hashes: &[Hash]) {
    /// for (hash, result) in hashes.iter().zip(rpc.get_transaction_bytes_batch(hashes).await) {
    ///     match result {
    ///         Ok(bytes) => println!("{hash}: {} bytes", bytes.len()),
    ///         Err(error) => eprintln!("{hash}: {error}"),
    ///     }
    /// }
    /// # }
    /// ```
    async fn get_transaction_bytes_batch(&self, tx_hashes: &[Hash]) -> Vec<Result<Vec<u8>>>
    where
        Self: Sync,
    {
        let mut results = Vec::with_capacity(tx_hashes.len());
        for tx_hash in tx_hashes {
            results.push(self.get_transaction_bytes(*tx_hash).await);
        }
        results
    }

    /// Streams blockchain logs using selective filtering based on synchronization state.
    ///
    /// This method intelligently selects which log filters to use based on whether
    /// the indexer is currently syncing historical data or processing live events.
    /// During initial sync, it uses `no_token` filters to exclude irrelevant token
    /// events. When synced, it uses all filters to capture complete event data.
    ///
    /// # Arguments
    /// * `start_block_number` - Starting block number for log retrieval
    /// * `filters` - Set of categorized filters (all, token, no_token)
    /// * `is_synced` - Whether the indexer has completed initial synchronization
    ///
    /// # Returns
    /// * `impl Stream<Item = Result<Log>>` - Stream of blockchain logs
    ///
    /// # Behavior
    /// * When `is_synced` is `false`: Uses `filter_set.no_token` to reduce log volume
    /// * When `is_synced` is `true`: Uses `filter_set.all` for complete coverage
    fn try_stream_logs<'a>(
        &'a self,
        start_block_number: u64,
        filters: FilterSet,
        is_synced: bool,
    ) -> Result<Pin<Box<dyn Stream<Item = BlockWithLogs> + Send + 'a>>>;

    /// Retrieves logs for a single address within an inclusive block range.
    ///
    /// This is used for targeted backfills when the indexer discovers a Safe
    /// after its address-scoped stream filters were built.
    async fn get_logs_for_address(
        &self,
        address: Address,
        topics: Vec<B256>,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<Log>>;

    /// Reads `getOwners()` and `getThreshold()` of a Safe, both pinned at `block`.
    ///
    /// Both calls use the same block, so the result is a consistent view of the Safe
    /// as of the end of that block.
    async fn get_safe_owners_and_threshold(&self, safe_address: Address, block: u64) -> Result<SafeOwnersSnapshot>;

    /// Reads owners and threshold of several Safes pinned at `block`, one result per Safe in input order.
    ///
    /// Implementations may batch the reads (Multicall3). A failing Safe (not a Safe, reverting call)
    /// only fails its own entry; an error of the whole call (RPC failure, pruned state) is the outer
    /// `Err`. The default reads the Safes one by one.
    async fn get_safe_owners_and_thresholds(
        &self,
        safe_addresses: Vec<Address>,
        block: u64,
    ) -> Result<Vec<Result<SafeOwnersSnapshot>>> {
        let mut snapshots = Vec::with_capacity(safe_addresses.len());
        for safe_address in safe_addresses {
            snapshots.push(self.get_safe_owners_and_threshold(safe_address, block).await);
        }
        Ok(snapshots)
    }

    /// Subscribes to the chain tip updates that drive post-finality verification.
    ///
    /// The indexer indexes some blocks before they are final. When the chain tip tracker publishes
    /// that these blocks are final, the indexer checks them again. An implementation that does not
    /// track the chain tip returns `None`, and post-finality verification stays off.
    fn subscribe_tip(&self) -> Option<watch::Receiver<Option<ChainTip>>> {
        None
    }

    /// Fetches the canonical logs of an inclusive block range with the given filters.
    ///
    /// This is the range version of [`Self::try_stream_logs`]. It uses the same filters and the same
    /// `eth_getLogs` request path, with the same block range chunking. But it does not wait for the
    /// tip to advance.
    ///
    /// # Errors
    ///
    /// Returns an [`RpcError`] if a log request fails. The default implementation always returns
    /// [`RpcError::Other`], because it cannot fetch the range.
    async fn get_logs_for_block_range(
        &self,
        filters: Vec<Filter>,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<SerializableLog>> {
        let _ = (filters, from_block, to_block);
        Err(RpcError::Other("log range fetch is not supported".to_string()))
    }

    /// Retrieves on-chain xdai balance of the given address.
    async fn get_xdai_balance(&self, address: Address) -> Result<XDaiBalance>;

    /// Retrieves the on-chain wxHOPR balance of a given address.
    async fn get_hopr_balance(&self, address: Address) -> Result<HoprBalance>;

    /// Retrieves the on-chain xHOPR balance of a given address.
    async fn get_xhopr_balance(&self, address: Address) -> Result<XHoprBalance>;

    /// Retrieves the wxHOPR token allowance for the given owner and spender.
    async fn get_hopr_allowance(&self, owner: Address, spender: Address) -> Result<HoprBalance>;

    /// Retrieves the transaction count for any Ethereum address with smart detection.
    ///
    /// This method supports multiple address types:
    /// - **EOAs (Externally Owned Accounts)**: Returns the transaction count via `eth_getTransactionCount` at the
    ///   `pending` block, i.e. including transactions still in the mempool
    /// - **Safe contracts**: Returns the Safe's internal nonce via `nonce()` function
    /// - **Other contracts**: Attempts `nonce()` call first, falls back to `eth_getTransactionCount` at the `pending`
    ///   block if it fails
    ///
    /// # Arguments
    /// * `address` - The Ethereum address (EOA or contract)
    ///
    /// # Returns
    /// * `Ok(u64)` - The current transaction count/nonce
    /// * `Err(RpcError)` - If both the nonce() call and eth_getTransactionCount fail
    async fn get_transaction_count(&self, address: Address) -> Result<u64>;

    /// Retrieves the notice period of channel closure from the Channels contract.
    async fn get_channel_closure_notice_period(&self) -> Result<Duration>;

    /// Retrieves the HOPR node management module address for a given Safe.
    ///
    /// Queries the Safe contract's enabled modules and identifies the one
    /// that implements the HoprNodeManagementModule interface by calling
    /// `isHoprNodeManagementModule()` on each candidate.
    ///
    /// The number of pages, the number of candidates and the total time are limited, because the
    /// address can belong to any contract.
    ///
    /// # Arguments
    /// * `safe_address` - The Safe contract address
    ///
    /// # Returns
    /// * `Ok(Some(Address))` - The HOPR module address if found
    /// * `Ok(None)` - If no HOPR module is found within the page and candidate limits, or the contract does not
    ///   implement `getModulesPaginated` (it reverts or returns no decodable data)
    /// * `Err(RpcError)` - If the RPC call fails for another reason or the lookup exceeds its time limit
    async fn get_hopr_module_from_safe(&self, safe_address: Address) -> Result<Option<Address>>;
}

#[cfg(test)]
mod tests {
    use hopr_bindings::exports::alloy::primitives::{Log as AlloyPrimitiveLog, LogData};

    use super::*;

    fn create_test_log(block_number: u64, tx_index: u64, log_index: u64) -> Log {
        Log {
            address: Address::default(),
            topics: vec![Hash::default()],
            data: vec![1, 2, 3].into(),
            tx_index,
            block_number,
            block_hash: Hash::default(),
            log_index: log_index.into(),
            tx_hash: Hash::default(),
            removed: false,
        }
    }

    #[test]
    fn test_log_conversion_to_raw_log() {
        let log = create_test_log(100, 5, 10);

        let raw_log: RawLog = log.clone().into();

        // Verify the raw log has the expected topics and data
        assert_eq!(raw_log.topics.len(), 1);
        assert_eq!(raw_log.data.len(), 3);
    }

    #[test]
    fn test_log_conversion_from_alloy_success() {
        let alloy_log = AlloyLog {
            inner: AlloyPrimitiveLog {
                address: AlloyAddress::ZERO,
                data: LogData::new_unchecked(vec![B256::ZERO], vec![1, 2, 3].into()),
            },
            block_hash: Some(B256::ZERO),
            block_number: Some(200),
            block_timestamp: None,
            transaction_hash: Some(B256::ZERO),
            transaction_index: Some(3),
            log_index: Some(7),
            removed: false,
        };

        let result: std::result::Result<Log, LogConversionError> = alloy_log.try_into();
        assert!(result.is_ok());

        let log = result.unwrap();
        assert_eq!(log.block_number, 200);
        assert_eq!(log.tx_index, 3);
        assert_eq!(log.log_index, primitive_types::U256::from(7));
        assert!(!log.removed);
    }

    #[test]
    fn test_log_conversion_missing_block_number_fails() {
        let alloy_log = AlloyLog {
            inner: AlloyPrimitiveLog {
                address: AlloyAddress::ZERO,
                data: LogData::new_unchecked(vec![B256::ZERO], vec![1, 2, 3].into()),
            },
            block_hash: Some(B256::ZERO),
            block_number: None, // Missing block number
            block_timestamp: None,
            transaction_hash: Some(B256::ZERO),
            transaction_index: Some(3),
            log_index: Some(7),
            removed: false,
        };

        let result: std::result::Result<Log, LogConversionError> = alloy_log.try_into();
        assert!(result.is_err());

        if let Err(e) = result {
            assert!(matches!(e, LogConversionError::MissingBlockNumber));
        }
    }

    #[test]
    fn test_log_conversion_missing_tx_index_fails() {
        let alloy_log = AlloyLog {
            inner: AlloyPrimitiveLog {
                address: AlloyAddress::ZERO,
                data: LogData::new_unchecked(vec![B256::ZERO], vec![1, 2, 3].into()),
            },
            block_hash: Some(B256::ZERO),
            block_number: Some(200),
            block_timestamp: None,
            transaction_hash: Some(B256::ZERO),
            transaction_index: None, // Missing tx index
            log_index: Some(7),
            removed: false,
        };

        let result: std::result::Result<Log, LogConversionError> = alloy_log.try_into();
        assert!(result.is_err());

        if let Err(e) = result {
            assert!(matches!(e, LogConversionError::MissingTransactionIndex));
        }
    }

    #[test]
    fn test_log_conversion_missing_log_index_fails() {
        let alloy_log = AlloyLog {
            inner: AlloyPrimitiveLog {
                address: AlloyAddress::ZERO,
                data: LogData::new_unchecked(vec![B256::ZERO], vec![1, 2, 3].into()),
            },
            block_hash: Some(B256::ZERO),
            block_number: Some(200),
            block_timestamp: None,
            transaction_hash: Some(B256::ZERO),
            transaction_index: Some(3),
            log_index: None, // Missing log index
            removed: false,
        };

        let result: std::result::Result<Log, LogConversionError> = alloy_log.try_into();
        assert!(result.is_err());

        if let Err(e) = result {
            assert!(matches!(e, LogConversionError::MissingLogIndex));
        }
    }

    #[test]
    fn test_log_to_serializable() {
        let log = create_test_log(150, 8, 12);

        let serializable: SerializableLog = log.clone().into();

        assert_eq!(serializable.block_number, 150);
        assert_eq!(serializable.tx_index, 8);
        assert_eq!(serializable.log_index, 12);
        assert!(!serializable.removed);
        assert!(serializable.processed.is_none());
        assert!(serializable.processed_at.is_none());
        assert!(serializable.checksum.is_none());
    }

    #[test]
    fn test_log_ordering_by_block() {
        let log1 = create_test_log(100, 0, 0);
        let log2 = create_test_log(101, 0, 0);

        assert!(log1 < log2);
        assert!(log2 > log1);
    }

    #[test]
    fn test_log_ordering_by_tx_index() {
        let log1 = create_test_log(100, 0, 0);
        let log2 = create_test_log(100, 1, 0);

        assert!(log1 < log2);
        assert!(log2 > log1);
    }

    #[test]
    fn test_log_ordering_by_log_index() {
        let log1 = create_test_log(100, 0, 0);
        let log2 = create_test_log(100, 0, 1);

        assert!(log1 < log2);
        assert!(log2 > log1);
    }

    #[test]
    fn test_log_ordering_complex() {
        let log1 = create_test_log(100, 0, 0);
        let log2 = create_test_log(100, 0, 1);
        let log3 = create_test_log(100, 1, 0);
        let log4 = create_test_log(101, 0, 0);

        assert!(log1 < log2);
        assert!(log2 < log3);
        assert!(log3 < log4);

        // Test transitivity
        assert!(log1 < log3);
        assert!(log1 < log4);
        assert!(log2 < log4);
    }

    #[test]
    fn test_log_equality() {
        let log1 = create_test_log(100, 5, 10);
        let log2 = create_test_log(100, 5, 10);

        assert_eq!(log1, log2);
        assert!(log1 >= log2);
        assert!(log1 <= log2);
    }

    #[test]
    fn test_log_display() {
        let log = create_test_log(100, 5, 10);
        let display_str = format!("{}", log);

        assert!(display_str.contains("log #10"));
        assert!(display_str.contains("tx #5"));
        assert!(display_str.contains("block #100"));
    }

    #[test]
    fn test_block_with_logs_is_empty() {
        let block = BlockWithLogs {
            block_id: 100,
            logs: BTreeSet::new(),
        };

        assert!(block.is_empty());
        assert_eq!(block.len(), 0);
    }

    #[test]
    fn test_block_with_logs_display() {
        let block = BlockWithLogs {
            block_id: 100,
            logs: BTreeSet::new(),
        };

        let display_str = format!("{}", block);
        assert!(display_str.contains("block #100"));
        assert!(display_str.contains("0 logs"));
    }
}
