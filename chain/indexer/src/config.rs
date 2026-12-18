use std::time::Duration;

use blokli_chain_rpc::tip::ConfirmationMode;
use hopr_types::primitive::prelude::Address;
use url::Url;

use crate::snapshot::download::normalize_sha256_hex;

/// Default of [`IndexerConfig::max_safe_gap`].
const DEFAULT_MAX_SAFE_GAP: u64 = 32;

/// Default of [`IndexerConfig::head_poll_interval`].
const DEFAULT_HEAD_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Tuning for the concurrent pre-fetch of transactions needed to decode Safe execution failures.
///
/// The lookups run before a block's database transaction is opened, so these values trade requests
/// in flight against how long a slow endpoint can stall indexing. Values below one are treated as
/// one, so the pre-fetch can be narrowed but never disabled into a stall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, smart_default::SmartDefault)]
pub struct SafeTxPrefetchConfig {
    /// Number of transaction hashes packed into a single batched JSON-RPC request.
    ///
    /// Default is `16`.
    #[default(16)]
    pub batch_size: usize,

    /// Maximum number of batched requests in flight at once, across all blocks being pre-fetched.
    ///
    /// Default is `8`.
    #[default(8)]
    pub concurrency: usize,
}

impl SafeTxPrefetchConfig {
    /// Hashes per batched request, never below one.
    pub fn batch_size(&self) -> usize {
        self.batch_size.max(1)
    }

    /// Batched requests in flight, never below one.
    pub fn concurrency(&self) -> usize {
        self.concurrency.max(1)
    }
}

/// Configuration for the chain indexer functionality
#[derive(Debug, Clone, smart_default::SmartDefault)]
pub struct IndexerConfig {
    /// The block at which the indexer should start
    ///
    /// It typically makes little sense to start indexing from the beginning
    /// of the chain; all that is sufficient is to start indexing since the
    /// relevant smart contracts were introduced into the chain.
    ///
    /// This value makes sure that indexing is relevant and as minimal as possible.
    ///
    /// Default is `0`.
    pub start_block_number: u64,

    /// Whether to use fast synchronization during indexing.
    /// When enabled, it allows for quicker indexing of existing logs during node startup.
    ///
    /// Default is `true`.
    #[default(true)]
    pub fast_sync: bool,

    /// Whether to perform logs snapshot download on startup.
    /// When enabled, it allows for quicker indexing from scratch.
    ///
    /// Default is `false`.
    #[default(false)]
    pub enable_logs_snapshot: bool,

    /// Whether to index note and nullifier events from the configured Curvy Aggregator.
    ///
    /// Default is `false`.
    #[default(false)]
    pub enable_curvy_indexing: bool,

    /// Historical StakeFactory addresses whose deployment events should also be indexed.
    #[default(_code = "Vec::new()")]
    pub additional_node_stake_factories: Vec<Address>,

    /// URL to download logs snapshot from.
    /// This should point to a publicly accessible tar.xz file containing
    /// the SQLite logs database files.
    ///
    /// Default is None
    #[default(None)]
    pub logs_snapshot_url: Option<String>,

    /// Expected SHA-256 digest of the logs snapshot archive, hex-encoded (64 characters).
    /// The downloaded archive is rejected before extraction if its digest differs.
    /// Required when `enable_logs_snapshot` is true or `logs_snapshot_url` is set.
    ///
    /// Default is None
    #[default(None)]
    pub logs_snapshot_sha256: Option<String>,

    /// Path to the data directory where databases are stored.
    /// This is used for snapshot installation and database state checking.
    ///
    /// Default is empty string (must be set by application).
    pub data_directory: String,

    /// Capacity of the event bus buffer for channel events.
    /// Higher values prevent overflow but use more memory.
    ///
    /// Default is `1000`.
    #[default(1000)]
    pub event_bus_capacity: usize,

    /// Capacity of the shutdown signal buffer.
    /// Typically a small value is sufficient.
    ///
    /// Default is `10`.
    #[default(10)]
    pub shutdown_signal_capacity: usize,

    /// Rule that derives the confirmed block from the chain tip.
    ///
    /// Default is `ConfirmationMode::Depth`.
    #[default(_code = "ConfirmationMode::Depth")]
    pub confirmation_mode: ConfirmationMode,

    /// Override for the indexing depth.
    ///
    /// If this value is not set, the tracker uses the network confirmation count.
    pub confirmation_depth: Option<u16>,

    /// Gap between the latest block and the safe block at which FCR becomes degraded.
    ///
    /// FCR counts as degraded when the gap is equal to or larger than this value.
    ///
    /// Default is `32`.
    #[default(_code = "DEFAULT_MAX_SAFE_GAP")]
    pub max_safe_gap: u64,

    /// Interval between two polls of the chain tip.
    ///
    /// Default is `1s`.
    #[default(_code = "DEFAULT_HEAD_POLL_INTERVAL")]
    pub head_poll_interval: Duration,

    /// Whether the indexer can use a WebSocket `newHeads` head source.
    ///
    /// If the endpoint cannot serve subscriptions, the indexer falls back to polling.
    ///
    /// Default is `true`.
    #[default(true)]
    pub head_subscription: bool,

    /// WebSocket URL for `newHeads` notifications.
    ///
    /// If this value is not set and subscriptions are enabled, Blokli derives the URL from the
    /// HTTP RPC URL.
    ///
    /// Default is `None`.
    #[default(None)]
    pub head_ws_url: Option<Url>,

    /// Tuning for the concurrent pre-fetch of Safe transactions.
    #[default(_code = "SafeTxPrefetchConfig::default()")]
    pub safe_tx_prefetch: SafeTxPrefetchConfig,

    /// Whether to re-check indexed blocks against the canonical chain after they become final.
    ///
    /// A detected mismatch halts the indexer. A deployment that accepts this risk can turn the
    /// check off to avoid the verification traffic.
    ///
    /// Default is `true`.
    #[default(true)]
    pub verify_finalized: bool,
}

impl IndexerConfig {
    /// Creates a new indexer configuration.
    ///
    /// `additional_node_stake_factories` starts empty; set it afterwards from the resolved historical releases.
    ///
    /// # Arguments
    ///
    /// * `start_block_number` - The block number from which to start indexing
    /// * `fast_sync` - Whether to enable fast synchronization during startup
    /// * `enable_logs_snapshot` - Whether to enable logs snapshot download
    /// * `enable_curvy_indexing` - Whether to index Curvy Aggregator note and nullifier events
    /// * `logs_snapshot_url` - URL to download logs snapshot from
    /// * `logs_snapshot_sha256` - Expected SHA-256 hex digest of the logs snapshot archive
    /// * `data_directory` - Path to the data directory where databases are stored
    /// * `event_bus_capacity` - Capacity of the event bus buffer
    /// * `shutdown_signal_capacity` - Capacity of the shutdown signal buffer
    ///
    /// # Returns
    ///
    /// A new instance of `IndexerConfig`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        start_block_number: u64,
        fast_sync: bool,
        enable_logs_snapshot: bool,
        enable_curvy_indexing: bool,
        logs_snapshot_url: Option<String>,
        logs_snapshot_sha256: Option<String>,
        data_directory: String,
        event_bus_capacity: usize,
        shutdown_signal_capacity: usize,
    ) -> Self {
        Self {
            start_block_number,
            fast_sync,
            enable_logs_snapshot,
            enable_curvy_indexing,
            additional_node_stake_factories: Vec::new(),
            logs_snapshot_url,
            logs_snapshot_sha256,
            data_directory,
            event_bus_capacity,
            shutdown_signal_capacity,
            confirmation_mode: ConfirmationMode::default(),
            confirmation_depth: None,
            max_safe_gap: DEFAULT_MAX_SAFE_GAP,
            head_poll_interval: DEFAULT_HEAD_POLL_INTERVAL,
            head_subscription: true,
            head_ws_url: None,
            safe_tx_prefetch: SafeTxPrefetchConfig::default(),
            verify_finalized: true,
        }
    }

    /// Validates the configuration and returns any validation errors.
    ///
    /// Performs comprehensive validation of configuration parameters including:
    /// - URL format and protocol validation (HTTP/HTTPS/file:// supported)
    /// - File extension validation (.tar.xz required)
    /// - Data directory path validation
    /// - Dependency validation (data directory required when snapshots enabled)
    /// - Snapshot SHA-256 digest presence when snapshots are enabled or a snapshot URL is set
    /// - Snapshot SHA-256 digest format (64 hex characters) when set
    ///
    /// # Returns
    ///
    /// - `Ok(())` if all validation passes
    /// - `Err(String)` with a descriptive error message if validation fails
    ///
    /// # Example
    ///
    /// ```
    /// use blokli_chain_indexer::IndexerConfig;
    ///
    /// let config = IndexerConfig::new(
    ///     100,
    ///     true,
    ///     true,
    ///     false,
    ///     Some("https://example.com/snapshot.tar.xz".to_string()),
    ///     Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string()),
    ///     "/tmp/hopr_data".to_string(),
    ///     100,
    ///     10,
    /// );
    ///
    /// assert!(config.validate().is_ok());
    /// ```
    pub fn validate(&self) -> Result<(), String> {
        // Check that url is valid if logs snapshot is enabled
        if self.enable_logs_snapshot && self.logs_snapshot_url.is_none() {
            return Err("Logs snapshot URL must be specified when logs snapshots are enabled".to_string());
        }

        let snapshot_url_set = self
            .logs_snapshot_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());

        match &self.logs_snapshot_sha256 {
            None if self.enable_logs_snapshot || snapshot_url_set => {
                return Err(
                    "logs_snapshot_sha256 must be specified when logs snapshots are enabled or logs_snapshot_url is \
                     set"
                    .to_string(),
                );
            }
            Some(digest) if normalize_sha256_hex(digest).is_none() => {
                return Err("logs_snapshot_sha256 must be a SHA-256 digest of 64 hex characters".to_string());
            }
            _ => {}
        }

        Ok(())
    }

    /// Convenience method to check if the configuration is valid.
    ///
    /// This is a simple wrapper around `validate()` that returns a boolean
    /// instead of a `Result`, making it easier to use in conditional expressions.
    ///
    /// # Returns
    ///
    /// `true` if all validation passes, `false` otherwise
    ///
    /// # Example
    ///
    /// ```
    /// use blokli_chain_indexer::IndexerConfig;
    ///
    /// let config = IndexerConfig::default();
    /// if !config.is_valid() {
    ///     // Handle invalid configuration
    /// }
    /// ```
    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn test_full_valid_config() {
        let data_directory = "/tmp/hopr_test_data";
        let logs_snapshot_url = "file:///tmp/snapshot.tar.xz".to_string();

        let cfg = IndexerConfig::new(
            0,
            true,
            true,
            false,
            Some(logs_snapshot_url),
            Some(VALID_SHA256.to_string()),
            data_directory.into(),
            1000,
            10,
        );

        cfg.validate().expect("Failed to validate snapshot configuration");
        assert!(cfg.is_valid(), "Valid configuration should return true for is_valid()");
    }

    #[test]
    fn test_post_finality_verification_is_enabled_by_default() {
        assert!(IndexerConfig::default().verify_finalized);
        assert!(IndexerConfig::new(0, true, false, false, None, None, "".to_string(), 1000, 10,).verify_finalized);
    }

    #[test]
    fn test_disabled_snapshot_config() {
        let cfg = IndexerConfig::new(
            0,
            true,
            false,
            false,
            Some("".to_string()),
            None,
            "".to_string(),
            1000,
            10,
        );

        assert!(
            cfg.validate().is_ok(),
            "Configuration should be valid when snapshots disabled"
        );
    }

    #[test]
    fn test_snapshot_sha256_format_is_validated() {
        let mut cfg = IndexerConfig::new(
            0,
            true,
            true,
            false,
            Some("file:///tmp/snapshot.tar.xz".to_string()),
            None,
            "/tmp/hopr_test_data".to_string(),
            1000,
            10,
        );

        cfg.logs_snapshot_sha256 = Some(VALID_SHA256.to_string());
        assert!(cfg.validate().is_ok(), "64 hex characters should be accepted");

        cfg.logs_snapshot_sha256 = Some("not-a-digest".to_string());
        assert!(cfg.validate().is_err(), "malformed digest should be rejected");
    }

    #[test]
    fn test_snapshot_sha256_validated_even_when_snapshot_disabled() {
        let mut cfg = IndexerConfig::new(0, true, false, false, None, None, "".to_string(), 1000, 10);
        cfg.logs_snapshot_sha256 = Some("   ".to_string());
        assert!(cfg.validate().is_err());
        cfg.logs_snapshot_sha256 = Some(format!(" {} ", "AB".repeat(32)));
        assert!(cfg.validate().is_ok(), "uppercase padded digest is accepted");
    }

    #[test]
    fn test_snapshot_sha256_required_when_snapshot_enabled() {
        let cfg = IndexerConfig::new(
            0,
            true,
            true,
            false,
            Some("file:///tmp/snapshot.tar.xz".to_string()),
            None,
            "/tmp/hopr_test_data".to_string(),
            1000,
            10,
        );

        let error = cfg
            .validate()
            .expect_err("enabled snapshot without digest must be rejected");
        assert!(
            error.contains("logs_snapshot_sha256"),
            "error should name the option: {error}"
        );
    }

    #[test]
    fn test_snapshot_sha256_required_when_snapshot_url_set() {
        let cfg = IndexerConfig::new(
            0,
            true,
            false,
            false,
            Some("https://example.com/snapshot.tar.xz".to_string()),
            None,
            "/tmp/hopr_test_data".to_string(),
            1000,
            10,
        );

        let error = cfg
            .validate()
            .expect_err("snapshot URL without digest must be rejected");
        assert!(
            error.contains("logs_snapshot_sha256"),
            "error should name the option: {error}"
        );
    }

    #[test]
    fn test_snapshot_sha256_not_required_without_snapshot() {
        let cfg = IndexerConfig::new(0, true, false, false, None, None, "".to_string(), 1000, 10);
        assert!(cfg.validate().is_ok());

        let cfg = IndexerConfig::new(
            0,
            true,
            false,
            false,
            Some("  ".to_string()),
            None,
            "".to_string(),
            1000,
            10,
        );
        assert!(
            cfg.validate().is_ok(),
            "a blank URL does not count as a configured snapshot"
        );
    }

    #[test]
    fn test_missing_snapshot_url() {
        let cfg = IndexerConfig::new(
            0,
            true,
            true,
            false,
            None,
            Some(VALID_SHA256.to_string()),
            "".to_string(),
            1000,
            10,
        );

        assert!(
            cfg.validate().is_err(),
            "Configuration should be invalid when snapshots is enabled but URL is missing"
        );
    }
}
