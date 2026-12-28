//! The chain indexer package encapsulates utilities responsible for processing the
//! on-chain data.
//!
//! The processing pipeline uses the RPC endpoint to extract a stream of blocks with logs
//! with the [`block::Indexer`] continually processing the stream utilizing
//! spawned threads.
//!
//! The processing itself transforms the on-chain data into hoprd specific data, while also
//! triggering specific actions for each event, ensuring finality, storing the data in the
//! local storage, and further reactively triggering higher level components of the business
//! logic.
//!
//! # Fast Synchronization
//!
//! The indexer supports fast synchronization through downloadable `hopr_logs.sql`
//! snapshot archives. The [`snapshot`] module provides secure download, extraction,
//! validation, and installation of those compressed snapshots, allowing nodes to
//! quickly catch up with the blockchain state instead of fetching all historical
//! logs from genesis from an RPC endpoint.

pub mod block;
pub mod config;
pub mod constants;
pub mod custom_abis;
pub mod errors;
pub mod handlers;
pub(crate) mod numeric;
pub(crate) mod safe_module_refresh;
pub(crate) mod safe_owner_refresh;
pub mod snapshot;
pub mod startup;
pub mod state;
#[cfg(test)]
pub(crate) mod test_postgres;
pub mod traits;
pub mod utils;
pub mod verification;

/// Configuration for the chain indexer functionality.
///
/// Includes settings for fast synchronization and snapshot downloads.
pub use config::{IndexerConfig, SafeTxPrefetchConfig};
/// Shared state for coordinating indexer operations with subscriptions
pub use state::IndexerState;
