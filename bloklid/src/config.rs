use std::{fmt, ops::RangeInclusive, time::Duration};

use blokli_chain_indexer::{snapshot::download::normalize_sha256_hex, utils::redact_url};
use blokli_chain_rpc::tip::ConfirmationMode;
use blokli_chain_types::{ChainConfig, ContractAddresses};
use blokli_db::utils::redact_database_url;
use hopr_types::primitive::primitives::Address;
use tracing::warn;
use url::{ParseError, Url};
use validator::ValidationError;

use crate::network::Network;

/// Default time between two polls of the chain tip.
const DEFAULT_HEAD_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Default gap from the latest block to the safe block at which FCR is degraded.
const DEFAULT_MAX_SAFE_GAP: u64 = 32;

/// Permitted values for `indexer.confirmation.depth`.
const CONFIRMATION_DEPTH_RANGE: RangeInclusive<u16> = 1..=100;

fn default_rpc_url() -> String {
    "http://localhost:8545".to_string()
}

fn default_data_directory() -> String {
    "data".to_string()
}

fn default_network() -> Network {
    Network::default()
}

fn default_safe_tx_prefetch_batch_size() -> usize {
    16
}

fn default_safe_tx_prefetch_concurrency() -> usize {
    8
}

fn default_max_block_range() -> u32 {
    10000
}

fn default_block_range_reprobe_interval() -> u32 {
    100
}

fn default_head_poll_interval() -> Duration {
    DEFAULT_HEAD_POLL_INTERVAL
}

fn default_max_safe_gap() -> u64 {
    DEFAULT_MAX_SAFE_GAP
}

/// PostgreSQL database configuration
///
/// Supports two formats:
/// 1. Simple URL: `url = "postgresql://user:pass@host:port/database"`
/// 2. Detailed components with individual fields (host, port, username, password, database)
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostgreSqlConfig {
    /// Connection URL (Option 1: simple URL format)
    #[serde(default)]
    pub url: Option<String>,
    /// Host (Option 2: detailed configuration)
    #[serde(default)]
    pub host: Option<String>,
    /// Port (Option 2: detailed configuration)
    #[serde(default)]
    pub port: Option<u16>,
    /// Username (Option 2: detailed configuration)
    #[serde(default)]
    pub username: Option<String>,
    /// Password (Option 2: detailed configuration)
    #[serde(default)]
    pub password: Option<String>,
    /// Database (Option 2: detailed configuration)
    #[serde(default)]
    pub database: Option<String>,
    /// Maximum number of connections
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

impl fmt::Debug for PostgreSqlConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = self.url.as_deref().map(redact_database_url);
        let password = self.password.as_ref().map(|_| "REDACTED");

        formatter
            .debug_struct("PostgreSqlConfig")
            .field("url", &url)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &password)
            .field("database", &self.database)
            .field("max_connections", &self.max_connections)
            .finish()
    }
}

/// SQLite database configuration
///
/// SQLite uses two separate database files to avoid write lock contention:
/// - Index database: Contains accounts, channels, announcements, node_info, chain_info
/// - Logs database: Contains log, log_status, log_topic_info tables
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqliteConfig {
    /// Path to the index SQLite database file (accounts, channels, etc.)
    /// Use ":memory:" for in-memory database
    #[serde(default = "default_sqlite_index_path")]
    pub index_path: String,

    /// Path to the logs SQLite database file (log tables)
    /// Use ":memory:" for in-memory database
    #[serde(default = "default_sqlite_logs_path")]
    pub logs_path: String,

    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_sqlite_index_path() -> String {
    "data/bloklid-index.db".to_string()
}

fn default_sqlite_logs_path() -> String {
    "data/bloklid-logs.db".to_string()
}

/// In-memory database configuration
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InMemoryConfig {
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

/// Database configuration supporting both PostgreSQL and SQLite
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DatabaseConfig {
    #[serde(rename = "postgresql")]
    PostgreSql(PostgreSqlConfig),
    #[serde(rename = "sqlite")]
    Sqlite(SqliteConfig),
    #[serde(rename = "in-memory")]
    InMemory(InMemoryConfig),
}

fn default_max_connections() -> u32 {
    10
}

/// Longest `application_name` PostgreSQL keeps; anything beyond is cut off by the server
const MAX_APPLICATION_NAME_LENGTH: usize = 63;

/// What a database connection pool is used for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolRole {
    /// Indexing and everything else that writes chain state
    Indexer,
    /// Serving GraphQL queries and subscriptions
    Api,
}

/// Name a connection pool reports to PostgreSQL: its role, then the host it runs on.
///
/// The role tells the pools of one process apart and the hostname (the pod name on Kubernetes)
/// tells processes apart. The role comes first so that it survives when a long hostname is cut
/// to the length PostgreSQL keeps.
pub fn pool_application_name(role: PoolRole) -> String {
    let role = match role {
        PoolRole::Indexer => "bloklid-indexer",
        PoolRole::Api => "bloklid-api",
    };

    match std::env::var("HOSTNAME") {
        Ok(hostname) if !hostname.is_empty() => format!("{role}@{hostname}")
            .chars()
            .take(MAX_APPLICATION_NAME_LENGTH)
            .collect(),
        _ => role.to_string(),
    }
}

impl DatabaseConfig {
    /// Convert database configuration to connection URL
    /// Constructs a database connection URL.
    ///
    /// For PostgreSQL:
    /// - If `url` is provided in config, returns it directly
    /// - Otherwise, constructs URL from individual fields with the following defaults:
    ///   - `host`: "localhost" if not specified
    ///   - `port`: 5432 if not specified
    ///   - `username`: empty string if not specified
    ///   - `password`: empty string if not specified
    ///   - `database`: empty string if not specified
    ///
    /// For SQLite, returns the path with read-write mode enabled.
    ///
    /// # Warning
    ///
    /// When using detailed PostgreSQL configuration fields instead of a full URL,
    /// ensure all required connection parameters are provided. Missing parameters
    /// will use defaults which may result in connection failures.
    pub fn to_url(&self) -> String {
        match self {
            DatabaseConfig::PostgreSql(pg_config) => {
                // If URL is provided, use it directly
                if let Some(url) = &pg_config.url {
                    return url.clone();
                }

                // Otherwise, construct from detailed fields
                let username = pg_config.username.as_deref().unwrap_or("");
                let password = pg_config.password.as_deref().unwrap_or("");
                let host = pg_config.host.as_deref().unwrap_or("localhost");
                let port = pg_config.port.unwrap_or(5432);
                let database = pg_config.database.as_deref().unwrap_or("");
                format!("postgresql://{}:{}@{}:{}/{}", username, password, host, port, database)
            }
            DatabaseConfig::Sqlite(sqlite_config) => {
                format!("sqlite://{}?mode=rwc", sqlite_config.index_path)
            }
            DatabaseConfig::InMemory(_) => "sqlite::memory:".to_string(),
        }
    }

    /// Get logs database URL (only applicable for SQLite)
    /// For PostgreSQL, returns None as it uses a single database
    /// For SQLite, returns the logs database URL
    pub fn to_logs_url(&self) -> Option<String> {
        match self {
            DatabaseConfig::PostgreSql(_) => None,
            DatabaseConfig::Sqlite(sqlite_config) => Some(format!("sqlite://{}?mode=rwc", sqlite_config.logs_path)),
            DatabaseConfig::InMemory(_) => Some("sqlite::memory:".to_string()),
        }
    }

    /// Get max_connections setting
    pub fn max_connections(&self) -> u32 {
        match self {
            DatabaseConfig::PostgreSql(pg_config) => pg_config.max_connections,
            DatabaseConfig::Sqlite(sqlite_config) => sqlite_config.max_connections,
            DatabaseConfig::InMemory(in_memory_config) => in_memory_config.max_connections,
        }
    }

    /// Inform if the db is stored in memory
    pub fn is_in_memory(&self) -> bool {
        matches!(self, DatabaseConfig::InMemory(_))
    }

    /// Whether the API server can open a connection pool of its own to this database.
    ///
    /// Only PostgreSQL can: a second pool to an in-memory SQLite database would be a different,
    /// empty database, and SQLite files gain nothing from a second pool.
    pub fn supports_dedicated_api_pool(&self) -> bool {
        matches!(self, DatabaseConfig::PostgreSql(_))
    }

    /// Display the database configuration with sensitive data redacted
    pub fn display_redacted(&self) -> String {
        match self {
            DatabaseConfig::PostgreSql(pg_config) => {
                let url_display = if let Some(url) = &pg_config.url {
                    format!("url={}", redact_database_url(url))
                } else {
                    let host = pg_config.host.as_deref().unwrap_or("localhost");
                    let port = pg_config.port.unwrap_or(5432);
                    let user = if pg_config.username.is_some() {
                        "configured".to_string()
                    } else {
                        "REDACTED".to_string()
                    };
                    let pass = pg_config
                        .password
                        .as_ref()
                        .map(|_| "REDACTED".to_string())
                        .unwrap_or("(none)".to_string());
                    let db = pg_config.database.as_deref().unwrap_or("bloklid");
                    format!(
                        "host={}, port={}, user={}, password={}, database={}",
                        host, port, user, pass, db
                    )
                };
                format!(
                    "PostgreSQL: {}, max_connections={}",
                    url_display, pg_config.max_connections
                )
            }
            DatabaseConfig::Sqlite(sqlite_config) => {
                format!(
                    "SQLite: index_path={}, logs_path={}, max_connections={}",
                    sqlite_config.index_path, sqlite_config.logs_path, sqlite_config.max_connections
                )
            }
            DatabaseConfig::InMemory(in_memory_config) => {
                format!(
                    "In-Memory Database: max_connections={}",
                    in_memory_config.max_connections
                )
            }
        }
    }
}

#[serde_with::serde_as]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault, validator::Validate)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub database: Option<DatabaseConfig>,

    #[default(_code = "default_data_directory()")]
    #[serde(default = "default_data_directory")]
    pub data_directory: String,

    #[default(_code = "default_network()")]
    #[serde(default = "default_network")]
    pub network: Network,

    /// Overrides the expected block time of the network, in whole milliseconds (for example 2500 for 2.5 s).
    /// When unset, the block time of the selected network is used.
    #[serde(default)]
    #[validate(custom(function = "validate_expected_block_time_ms"))]
    pub expected_block_time_ms: Option<u64>,

    #[default(_code = "default_rpc_url()")]
    #[serde(default = "default_rpc_url")]
    pub rpc_url: String,

    /// WebSocket URL for `newHeads` notifications. This value is optional.
    ///
    /// If it is not set, bloklid uses `rpc_url` and replaces `http(s)` with `ws(s)`.
    #[serde(default)]
    #[validate(custom(function = "validate_rpc_ws_url"))]
    pub rpc_ws_url: Option<String>,

    /// Hard cap on RPC requests per second (`None` = 100, `Some(0)` = unlimited).
    #[serde(default)]
    pub max_rpc_requests_per_sec: Option<u32>,

    #[default(10000)]
    #[serde(default = "default_max_block_range")]
    pub max_block_range: u32,

    #[default(100)]
    #[serde(default = "default_block_range_reprobe_interval")]
    pub block_range_reprobe_interval: u32,

    #[serde(default)]
    #[validate(custom(function = "validate_indexer"))]
    pub indexer: IndexerConfig,

    #[serde(default)]
    #[validate(custom(function = "validate_api"))]
    pub api: ApiConfig,

    #[serde(default)]
    pub telemetry: TelemetryConfig,

    #[serde(default, rename = "contracts")]
    pub contracts_override: Option<ContractAddresses>,

    /// Optional Curvy Aggregator proxy address. The Vault and optional
    /// PortalFactory addresses are resolved from this contract during startup.
    /// This overrides the value in `[contracts]` when both are configured.
    #[serde_as(as = "Option<serde_with::DisplayFromStr>")]
    #[serde(default)]
    pub curvy_aggregator: Option<Address>,

    #[serde(skip)]
    #[default(None)]
    pub chain_network: Option<ChainConfig>,

    #[serde(skip)]
    #[default(_code = "ContractAddresses::default()")]
    pub contracts: ContractAddresses,
}

fn validate_indexer(indexer: &IndexerConfig) -> Result<(), validator::ValidationError> {
    indexer
        .validate()
        .map_err(|message| validator::ValidationError::new("indexer").with_message(message.into()))
}

fn validate_api(api: &ApiConfig) -> Result<(), validator::ValidationError> {
    if api.database_max_connections == 0 {
        return Err(validator::ValidationError::new("api.database_max_connections")
            .with_message("api.database_max_connections must be greater than 0".into()));
    }
    if api.max_concurrent_snapshots == 0 {
        return Err(validator::ValidationError::new("api.max_concurrent_snapshots")
            .with_message("api.max_concurrent_snapshots must be greater than 0".into()));
    }
    if u64::try_from(api.max_concurrent_snapshots).unwrap_or(u64::MAX) >= u64::from(api.database_max_connections) {
        warn!(
            database_max_connections = api.database_max_connections,
            max_concurrent_snapshots = api.max_concurrent_snapshots,
            "snapshot loads can take every connection of the API pool"
        );
    }
    Ok(())
}

/// Smallest accepted value of `expected_block_time_ms`, in milliseconds.
pub const MIN_EXPECTED_BLOCK_TIME_MS: u64 = 100;
/// Largest accepted value of `expected_block_time_ms`, in milliseconds.
pub const MAX_EXPECTED_BLOCK_TIME_MS: u64 = 60_000;

/// Makes sure that `expected_block_time_ms` is within `MIN_EXPECTED_BLOCK_TIME_MS..=MAX_EXPECTED_BLOCK_TIME_MS`.
fn validate_expected_block_time_ms(value: u64) -> Result<(), ValidationError> {
    if !(MIN_EXPECTED_BLOCK_TIME_MS..=MAX_EXPECTED_BLOCK_TIME_MS).contains(&value) {
        return Err(ValidationError::new("expected_block_time_ms").with_message(
            format!(
                "expected_block_time_ms must be between {MIN_EXPECTED_BLOCK_TIME_MS} and {MAX_EXPECTED_BLOCK_TIME_MS} \
                 milliseconds, got {value}"
            )
            .into(),
        ));
    }
    Ok(())
}

/// Parses a value of `rpc_ws_url`.
///
/// The parser ignores white space at the start and at the end. A blank value gives `None`.
fn parse_rpc_ws_url(value: &str) -> Result<Option<Url>, ParseError> {
    let raw = value.trim();
    if raw.is_empty() {
        return Ok(None);
    }

    Url::parse(raw).map(Some)
}

/// Makes sure that `rpc_ws_url` is blank or is a valid URL with the `ws` or `wss` scheme.
fn validate_rpc_ws_url(value: &str) -> Result<(), ValidationError> {
    let Some(url) = parse_rpc_ws_url(value)
        .map_err(|error| ValidationError::new("rpc_ws_url").with_message(error.to_string().into()))?
    else {
        return Ok(());
    };

    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(ValidationError::new("rpc_ws_url").with_message("rpc_ws_url must use the ws or wss scheme".into()));
    }

    Ok(())
}

impl Config {
    /// Logs a warning when `expected_block_time_ms` overrides the block time of a network other than Anvil.
    ///
    /// The override exists to follow the block time of a local Anvil node. On a public network it hides the real
    /// block time from clients.
    pub fn warn_on_block_time_override(&self) {
        if let Some(value) = self.expected_block_time_ms
            && self.network != Network::AnvilLocalhost
        {
            warn!(
                network = %self.network,
                expected_block_time_ms = value,
                "expected_block_time_ms overrides the block time of a non-anvil network"
            );
        }
    }

    /// Returns the expected block time: `expected_block_time_ms` when set, else the one of the network.
    pub fn expected_block_time(&self) -> Duration {
        self.expected_block_time_ms.map_or_else(
            || Duration::from_secs(self.network.expected_block_time()),
            Duration::from_millis,
        )
    }

    /// Returns the expected block time in whole seconds, rounded up, for the GraphQL `expectedBlockTime` field.
    ///
    /// The field is an integer number of seconds, so a fractional block time is rounded up to stay an upper bound.
    pub fn expected_block_time_secs(&self) -> u64 {
        self.expected_block_time()
            .as_millis()
            .div_ceil(1000)
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// Returns `rpc_ws_url` as a parsed URL.
    ///
    /// The value is `None` when `rpc_ws_url` is not set or is blank.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] when `rpc_ws_url` is set but is not a valid URL.
    pub fn parsed_rpc_ws_url(&self) -> Result<Option<Url>, ParseError> {
        match self.rpc_ws_url.as_deref() {
            Some(value) => parse_rpc_ws_url(value),
            None => Ok(None),
        }
    }

    /// Display the configuration with sensitive data redacted
    pub fn display_redacted(&self) -> String {
        let mut output = String::new();
        output.push_str("Configuration:\n");
        output.push_str(&format!("  network: {}\n", self.network));
        output.push_str(&format!("  rpc_url: {}\n", redact_url(&self.rpc_url)));
        if let Some(rpc_ws_url) = &self.rpc_ws_url {
            output.push_str(&format!("  rpc_ws_url: {}\n", redact_url(rpc_ws_url)));
        }
        output.push_str(&format!("  data_directory: {}\n", self.data_directory));
        output.push_str(&format!(
            "  max_rpc_requests_per_sec: {:?}\n",
            self.max_rpc_requests_per_sec
        ));
        output.push_str(&format!("  max_block_range: {}\n", self.max_block_range));
        output.push_str(&format!(
            "  block_range_reprobe_interval: {}\n",
            self.block_range_reprobe_interval
        ));

        if let Some(db_config) = &self.database {
            output.push_str(&format!("  database: {}\n", db_config.display_redacted()));
        } else {
            output.push_str("  database: (not configured)\n");
        }

        output.push_str(&format!("  indexer.fast_sync: {}\n", self.indexer.fast_sync));
        output.push_str(&format!(
            "  indexer.enable_logs_snapshot: {}\n",
            self.indexer.enable_logs_snapshot
        ));
        output.push_str(&format!(
            "  indexer.enable_curvy_indexing: {}\n",
            self.indexer.enable_curvy_indexing
        ));
        output.push_str(&format!(
            "  indexer.head_tracking.head_poll_interval: {:?}\n",
            self.indexer.head_tracking.head_poll_interval
        ));
        output.push_str(&format!(
            "  indexer.confirmation.mode: {:?}\n",
            self.indexer.confirmation.mode
        ));
        output.push_str(&format!(
            "  indexer.confirmation.depth: {:?}\n",
            self.indexer.confirmation.depth
        ));
        output.push_str(&format!(
            "  indexer.confirmation.max_safe_gap: {}\n",
            self.indexer.confirmation.max_safe_gap
        ));
        output.push_str(&format!(
            "  indexer.confirmation.verify_finalized: {}\n",
            self.indexer.confirmation.verify_finalized
        ));

        if let Some(snapshot_url) = &self.indexer.logs_snapshot_url {
            output.push_str(&format!("  indexer.logs_snapshot_url: {}\n", redact_url(snapshot_url)));
        }
        if let Some(snapshot_sha256) = &self.indexer.logs_snapshot_sha256 {
            output.push_str(&format!("  indexer.logs_snapshot_sha256: {snapshot_sha256}\n"));
        }

        output.push_str(&format!("  api.enabled: {}\n", self.api.enabled));
        output.push_str(&format!("  api.bind_address: {}\n", self.api.bind_address));
        output.push_str(&format!("  api.playground_enabled: {}\n", self.api.playground_enabled));
        output.push_str(&format!("  api.gas_multiplier: {}\n", self.api.gas_multiplier));
        output.push_str(&format!(
            "  api.min_priority_fee_per_gas: {}\n",
            self.api.min_priority_fee_per_gas
        ));
        output.push_str(&format!(
            "  api.max_priority_fee_per_gas: {}\n",
            self.api.max_priority_fee_per_gas
        ));
        output.push_str(&format!(
            "  api.min_max_fee_per_gas: {}\n",
            self.api.min_max_fee_per_gas
        ));
        output.push_str(&format!(
            "  api.max_max_fee_per_gas: {}\n",
            self.api.max_max_fee_per_gas
        ));
        output.push_str(&format!(
            "  api.base_fee_headroom_factor: {}\n",
            self.api.base_fee_headroom_factor
        ));
        output.push_str(&format!("  api.max_query_depth: {}\n", self.api.max_query_depth));
        output.push_str(&format!(
            "  api.max_query_complexity: {}\n",
            self.api.max_query_complexity
        ));
        output.push_str(&format!(
            "  api.database_max_connections: {}\n",
            self.api.database_max_connections
        ));
        output.push_str(&format!(
            "  api.max_concurrent_snapshots: {}\n",
            self.api.max_concurrent_snapshots
        ));
        output.push_str(&format!(
            "  api.snapshot_queue_timeout: {:?}\n",
            self.api.snapshot_queue_timeout
        ));
        output.push_str(&format!(
            "  api.transactions.max_submitted_transactions: {}\n",
            self.api.transactions.max_submitted_transactions
        ));
        output.push_str(&format!(
            "  api.transactions.max_submitted_transactions_per_identity: {}\n",
            self.api.transactions.max_submitted_transactions_per_identity
        ));
        output.push_str(&format!(
            "  api.transactions.max_replacements_per_nonce: {}\n",
            self.api.transactions.max_replacements_per_nonce
        ));
        output.push_str(&format!(
            "  api.transactions.terminal_transaction_ttl: {:?}\n",
            self.api.transactions.terminal_transaction_ttl
        ));
        output.push_str(&format!(
            "  api.transactions.max_terminal_transactions: {}\n",
            self.api.transactions.max_terminal_transactions
        ));
        output.push_str(&format!(
            "  api.transactions.max_queued_trace_jobs: {}\n",
            self.api.transactions.max_queued_trace_jobs
        ));
        output.push_str(&format!(
            "  api.transactions.max_concurrent_trace_jobs: {}\n",
            self.api.transactions.max_concurrent_trace_jobs
        ));
        output.push_str(&format!(
            "  api.transactions.unmined_timeout: {:?}\n",
            self.api.transactions.unmined_timeout
        ));
        output.push_str(&format!(
            "  api.transactions.request_timeout: {:?}\n",
            self.api.transactions.request_timeout
        ));
        output.push_str(&format!(
            "  api.transactions.safe_inspection_timeout: {:?}\n",
            self.api.transactions.safe_inspection_timeout
        ));
        output.push_str(&format!(
            "  api.transactions.revert_reason_timeout: {:?}\n",
            self.api.transactions.revert_reason_timeout
        ));
        output.push_str(&format!(
            "  api.transactions.max_concurrent_checks: {}\n",
            self.api.transactions.max_concurrent_checks
        ));
        output.push_str(&format!(
            "  api.transactions.enable_revert_reason_tracing: {}\n",
            self.api.transactions.enable_revert_reason_tracing
        ));
        output.push_str(&format!(
            "  api.transactions.enable_hopr_action_validation: {}\n",
            self.api.transactions.enable_hopr_action_validation
        ));
        output.push_str(&format!(
            "  api.transactions.hopr_action_ttl: {:?}\n",
            self.api.transactions.hopr_action_ttl
        ));
        output.push_str(&format!(
            "  api.transactions.hopr_invalid_action_threshold: {}\n",
            self.api.transactions.hopr_invalid_action_threshold
        ));
        output.push_str(&format!(
            "  api.transactions.hopr_invalid_action_cooldown: {:?}\n",
            self.api.transactions.hopr_invalid_action_cooldown
        ));
        output.push_str(&format!(
            "  api.sse_keepalive.enabled: {}\n",
            self.api.sse_keepalive.enabled
        ));
        output.push_str(&format!(
            "  api.sse_keepalive.interval: {:?}\n",
            self.api.sse_keepalive.interval
        ));
        output.push_str(&format!(
            "  api.health.max_indexer_lag: {}\n",
            self.api.health.max_indexer_lag
        ));
        output.push_str(&format!("  api.health.timeout: {:?}\n", self.api.health.timeout));
        output.push_str(&format!(
            "  api.health.readiness_check_interval: {:?}\n",
            self.api.health.readiness_check_interval
        ));
        output.push_str(&format!(
            "  telemetry.metric_export_interval: {:?}\n",
            self.telemetry.metric_export_interval
        ));
        output.push_str(&format!("  telemetry.otlp_signals: {}\n", self.telemetry.otlp_signals));
        if let Some(otlp_endpoint) = &self.telemetry.otlp_endpoint {
            output.push_str(&format!("  telemetry.otlp_endpoint: {}\n", redact_url(otlp_endpoint)));
        }

        output
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    #[serde(default)]
    pub otlp_endpoint: Option<String>,

    #[default(_code = "Duration::from_secs(15)")]
    #[serde(default = "default_metric_export_interval", with = "humantime_serde")]
    pub metric_export_interval: Duration,

    #[default(_code = "default_otlp_signals()")]
    #[serde(default = "default_otlp_signals")]
    pub otlp_signals: String,
}

/// Configuration for how the indexer follows the chain head.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct HeadTrackingConfig {
    /// If `true`, the indexer uses WebSocket `newHeads` notifications.
    ///
    /// If the RPC endpoint cannot serve subscriptions, the indexer uses polling.
    /// Set this value to `false` to always use polling.
    #[default(true)]
    #[serde(default = "default_true")]
    pub head_subscription: bool,

    /// Time between two polls of the chain tip. The value must be greater than 0.
    ///
    /// Each poll is one batched JSON-RPC request with three `eth_getBlockByNumber` calls
    /// (latest, safe, finalized).
    #[default(_code = "default_head_poll_interval()")]
    #[serde(default = "default_head_poll_interval", with = "humantime_serde")]
    pub head_poll_interval: Duration,
}

/// Configuration for the rule that gives the confirmed block.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct IndexerConfirmationConfig {
    /// Confirmation rule. The default is `depth` on all networks.
    #[serde(default)]
    pub mode: ConfirmationMode,

    /// Number of blocks behind the latest block for `depth` and for the fallback of `safe_or_depth`.
    ///
    /// If it is not set, the network value applies. The value must be from 1 to 100.
    #[serde(default)]
    pub depth: Option<u16>,

    /// If the gap from the latest block to the safe block is this value or more, FCR is degraded.
    ///
    /// The value must be at least 1.
    #[default(_code = "default_max_safe_gap()")]
    #[serde(default = "default_max_safe_gap")]
    pub max_safe_gap: u64,

    /// If `true`, post-finality verification compares indexed blocks with the canonical chain
    /// after the blocks become final.
    ///
    /// The default is `true`.
    #[default(true)]
    #[serde(default = "default_true")]
    pub verify_finalized: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct IndexerConfig {
    #[default(true)]
    #[serde(default = "default_true")]
    pub fast_sync: bool,

    #[default(false)]
    #[serde(default = "default_false")]
    pub enable_logs_snapshot: bool,

    #[default(false)]
    #[serde(default = "default_false")]
    pub enable_curvy_indexing: bool,

    #[serde(default)]
    pub logs_snapshot_url: Option<String>,

    /// Expected SHA-256 digest (64 hex characters) of the logs snapshot archive.
    /// An archive with a different digest is rejected before extraction.
    /// Required when `enable_logs_snapshot` is true or `logs_snapshot_url` is set.
    #[serde(default)]
    pub logs_snapshot_sha256: Option<String>,

    #[serde(default)]
    pub subscription: SubscriptionConfig,

    /// Configuration for chain head tracking.
    #[serde(default)]
    pub head_tracking: HeadTrackingConfig,

    /// Configuration for the confirmation rule.
    #[serde(default)]
    pub confirmation: IndexerConfirmationConfig,

    #[serde(default)]
    pub safe_tx_prefetch: SafeTxPrefetchConfig,
}

/// Tuning for the concurrent pre-fetch of transactions needed to decode Safe execution failures
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct SafeTxPrefetchConfig {
    /// Number of transaction hashes packed into a single batched JSON-RPC request
    #[default(16)]
    #[serde(default = "default_safe_tx_prefetch_batch_size")]
    pub batch_size: usize,

    /// Maximum number of batched requests in flight at once
    #[default(8)]
    #[serde(default = "default_safe_tx_prefetch_concurrency")]
    pub concurrency: usize,
}

impl IndexerConfig {
    /// Makes sure that the indexer configuration obeys these rules:
    ///
    /// - `head_tracking.head_poll_interval` must be greater than 0.
    /// - If `confirmation.depth` is set, it must be from 1 to 100.
    /// - `confirmation.max_safe_gap` must be at least 1.
    /// - If `enable_logs_snapshot` is true or `logs_snapshot_url` is not empty, `logs_snapshot_sha256` must be set.
    /// - If `logs_snapshot_sha256` is set, it must be a SHA-256 digest of 64 hex characters.
    ///
    /// # Errors
    ///
    /// Returns a message about the first rule that the configuration does not obey.
    pub fn validate(&self) -> Result<(), String> {
        if self.head_tracking.head_poll_interval.is_zero() {
            return Err("indexer.head_tracking.head_poll_interval must be greater than 0".to_string());
        }

        if let Some(depth) = self.confirmation.depth
            && !CONFIRMATION_DEPTH_RANGE.contains(&depth)
        {
            return Err(format!(
                "indexer.confirmation.depth must be between {} and {}",
                CONFIRMATION_DEPTH_RANGE.start(),
                CONFIRMATION_DEPTH_RANGE.end()
            ));
        }

        if self.confirmation.max_safe_gap == 0 {
            return Err("indexer.confirmation.max_safe_gap must be at least 1".to_string());
        }

        let snapshot_url_set = self
            .logs_snapshot_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());

        match &self.logs_snapshot_sha256 {
            None if self.enable_logs_snapshot || snapshot_url_set => Err("indexer.logs_snapshot_sha256 must be \
                                                                          specified when \
                                                                          indexer.enable_logs_snapshot is true or \
                                                                          indexer.logs_snapshot_url is set"
                .to_string()),
            Some(digest) if normalize_sha256_hex(digest).is_none() => {
                Err("indexer.logs_snapshot_sha256 must be a SHA-256 digest of 64 hex characters".to_string())
            }
            _ => Ok(()),
        }
    }
}

/// Configuration for GraphQL subscription behavior
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionConfig {
    /// Capacity of the event bus buffer for channel events
    /// Higher values prevent overflow but use more memory
    #[default(1000)]
    #[serde(default = "default_event_bus_capacity")]
    pub event_bus_capacity: usize,

    /// Capacity of the shutdown signal buffer
    /// Typically a small value is sufficient
    #[default(10)]
    #[serde(default = "default_shutdown_signal_capacity")]
    pub shutdown_signal_capacity: usize,
}

#[serde_with::serde_as]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    #[default(true)]
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde_as(as = "serde_with::DisplayFromStr")]
    #[default(_code = "default_api_bind_address()")]
    #[serde(default = "default_api_bind_address")]
    pub bind_address: std::net::SocketAddr,

    #[default(false)]
    #[serde(default = "default_false")]
    pub playground_enabled: bool,

    #[default(1.0)]
    #[serde(default = "default_api_gas_multiplier")]
    pub gas_multiplier: f64,

    #[default(blokli_api::config::DEFAULT_MIN_PRIORITY_FEE_PER_GAS)]
    #[serde(default = "default_api_min_priority_fee_per_gas")]
    pub min_priority_fee_per_gas: u64,

    #[default(blokli_api::config::DEFAULT_MAX_PRIORITY_FEE_PER_GAS)]
    #[serde(default = "default_api_max_priority_fee_per_gas")]
    pub max_priority_fee_per_gas: u64,

    #[default(blokli_api::config::DEFAULT_MIN_MAX_FEE_PER_GAS)]
    #[serde(default = "default_api_min_max_fee_per_gas")]
    pub min_max_fee_per_gas: u64,

    #[default(blokli_api::config::DEFAULT_MAX_MAX_FEE_PER_GAS)]
    #[serde(default = "default_api_max_max_fee_per_gas")]
    pub max_max_fee_per_gas: u64,

    #[default(blokli_api::config::DEFAULT_BASE_FEE_HEADROOM_FACTOR)]
    #[serde(default = "default_api_base_fee_headroom_factor")]
    pub base_fee_headroom_factor: f64,

    #[serde(default)]
    pub sse_keepalive: SseKeepAliveConfig,

    #[serde(default)]
    pub health: HealthConfig,

    #[serde(default)]
    pub transactions: TransactionConfig,

    #[default(8)]
    #[serde(default = "default_max_query_depth")]
    pub max_query_depth: usize,

    #[default(500)]
    #[serde(default = "default_max_query_complexity")]
    pub max_query_complexity: usize,

    /// Size of the API server's own PostgreSQL connection pool. The indexer keeps the pool sized
    /// by `database.max_connections`, so API queries and subscriptions cannot take connections
    /// away from indexing. Transaction submission and monitoring still look up Safes and channels
    /// through the indexer's pool. Must be greater than 0.
    /// SQLite and in-memory databases share the indexer's connections and ignore this setting.
    #[default(10)]
    #[serde(default = "default_api_database_max_connections")]
    pub database_max_connections: u32,

    /// Maximum number of subscription snapshots loaded from the database at the same time.
    /// Must be greater than 0. Keep it below `database_max_connections` so that queries always
    /// find a free connection.
    #[default(8)]
    #[serde(default = "default_max_concurrent_snapshots")]
    pub max_concurrent_snapshots: usize,

    /// How long a subscription waits for its turn to load a snapshot before it is ended.
    #[default(_code = "Duration::from_secs(10)")]
    #[serde(default = "default_snapshot_queue_timeout", with = "humantime_serde")]
    pub snapshot_queue_timeout: Duration,
}

/// Configuration for transaction submission and optional Safe revert tracing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct TransactionConfig {
    /// Global limit for transactions awaiting receipt monitoring. `0` means unbounded.
    ///
    /// Applies to asynchronous submissions only, since they are the only ones
    /// tracked by the background receipt monitor.
    #[default(1024)]
    #[serde(default = "default_max_submitted_transactions")]
    pub max_submitted_transactions: usize,

    /// Per-signer limit for transactions awaiting receipt monitoring. `0` means unbounded.
    #[default(64)]
    #[serde(default = "default_max_submitted_transactions_per_identity")]
    pub max_submitted_transactions_per_identity: usize,

    /// Fee-bumped replacements accepted per signer and nonce while a transaction of that nonce is
    /// pending, the original not counted. The count restarts once no transaction of the nonce
    /// is pending any more. `0` refuses every replacement.
    #[default(3)]
    #[serde(default = "default_max_replacements_per_nonce")]
    pub max_replacements_per_nonce: usize,

    /// How long terminal transaction records remain queryable. `0s` disables TTL eviction.
    #[default(_code = "Duration::from_secs(24 * 60 * 60)")]
    #[serde(default = "default_terminal_transaction_ttl", with = "humantime_serde")]
    pub terminal_transaction_ttl: Duration,

    /// Maximum terminal transaction records retained in memory. `0` means unbounded.
    #[default(10000)]
    #[serde(default = "default_max_terminal_transactions")]
    pub max_terminal_transactions: usize,

    /// Maximum number of optional Safe revert-reason trace jobs waiting to run. `0` means unbounded.
    #[default(128)]
    #[serde(default = "default_max_queued_trace_jobs")]
    pub max_queued_trace_jobs: usize,

    /// Number of concurrent optional Safe revert-reason trace jobs. `0` means unbounded.
    #[default(2)]
    #[serde(default = "default_max_concurrent_trace_jobs")]
    pub max_concurrent_trace_jobs: usize,

    /// How long a submitted transaction may stay unmined before it is marked as timed out and
    /// diagnosed. Must be greater than `0s`.
    #[default(_code = "Duration::from_secs(45)")]
    #[serde(default = "default_unmined_timeout", with = "humantime_serde")]
    pub unmined_timeout: Duration,

    /// Maximum time allowed for one transaction receipt RPC request. Must be greater than `0s`.
    #[default(_code = "Duration::from_secs(30)")]
    #[serde(default = "default_transaction_request_timeout", with = "humantime_serde")]
    pub request_timeout: Duration,

    /// Maximum time allowed to determine the inner outcome of a confirmed Safe transaction.
    /// Must be greater than `0s`.
    #[default(_code = "Duration::from_secs(30)")]
    #[serde(default = "default_safe_inspection_timeout", with = "humantime_serde")]
    pub safe_inspection_timeout: Duration,

    /// Maximum time allowed for one optional Safe revert-reason trace. Must be greater than `0s`.
    #[default(_code = "Duration::from_secs(30)")]
    #[serde(default = "default_revert_reason_timeout", with = "humantime_serde")]
    pub revert_reason_timeout: Duration,

    /// Maximum number of transaction receipt checks running concurrently. Must be greater than `0`.
    #[default(16)]
    #[serde(default = "default_max_concurrent_checks")]
    pub max_concurrent_checks: usize,

    /// Whether to request optional Safe revert reasons through debug tracing.
    #[default(true)]
    #[serde(default = "default_true")]
    pub enable_revert_reason_tracing: bool,

    /// Whether to apply the HOPR-aware policy to supported HOPR node-management transactions.
    ///
    /// When disabled, every transaction keeps generic Blokli behaviour. Transactions the
    /// policy does not recognise are unaffected either way.
    ///
    /// Off unless set explicitly, so an existing deployment does not start rejecting or
    /// deduplicating transactions before its clients understand the new result types.
    #[default(false)]
    #[serde(default)]
    pub enable_hopr_action_validation: bool,

    /// How long one logical HOPR action stays deduplicated while its transaction is tracked.
    ///
    /// This is an upper bound: an action whose transaction already concluded is released
    /// earlier.
    #[default(_code = "Duration::from_secs(120)")]
    #[serde(default = "default_hopr_action_ttl", with = "humantime_serde")]
    pub hopr_action_ttl: Duration,

    /// Consecutive deterministically invalid submissions of one operation by one signer
    /// before that signer is put on cooldown. `0` disables invalid-action suppression.
    #[default(3)]
    #[serde(default = "default_hopr_invalid_action_threshold")]
    pub hopr_invalid_action_threshold: u32,

    /// How long a signer is suppressed for an operation once the threshold is reached.
    #[default(_code = "Duration::from_secs(60)")]
    #[serde(default = "default_hopr_invalid_action_cooldown", with = "humantime_serde")]
    pub hopr_invalid_action_cooldown: Duration,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct SseKeepAliveConfig {
    #[default(true)]
    #[serde(default = "default_sse_keepalive_enabled")]
    pub enabled: bool,

    #[default(_code = "Duration::from_secs(15)")]
    #[serde(default = "default_sse_keepalive_interval", with = "humantime_serde")]
    pub interval: Duration,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, smart_default::SmartDefault)]
#[serde(deny_unknown_fields)]
pub struct HealthConfig {
    /// Maximum allowed indexer lag (in blocks) before readiness check fails
    #[default(10)]
    #[serde(default = "default_max_indexer_lag")]
    pub max_indexer_lag: u64,

    /// Timeout for health check queries
    #[default(_code = "Duration::from_millis(5000)")]
    #[serde(default = "default_health_timeout", with = "humantime_serde")]
    pub timeout: Duration,

    /// Interval for periodic readiness checks
    #[default(_code = "Duration::from_secs(60)")]
    #[serde(default = "default_readiness_check_interval", with = "humantime_serde")]
    pub readiness_check_interval: Duration,
}

fn default_api_bind_address() -> std::net::SocketAddr {
    "127.0.0.1:8080".parse().unwrap()
}

// Helper functions for serde defaults that respect SmartDefault values
fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn default_event_bus_capacity() -> usize {
    1000
}

fn default_shutdown_signal_capacity() -> usize {
    10
}

fn default_sse_keepalive_enabled() -> bool {
    true
}

fn default_api_gas_multiplier() -> f64 {
    1.0
}

fn default_api_min_priority_fee_per_gas() -> u64 {
    blokli_api::config::DEFAULT_MIN_PRIORITY_FEE_PER_GAS
}

fn default_api_max_priority_fee_per_gas() -> u64 {
    blokli_api::config::DEFAULT_MAX_PRIORITY_FEE_PER_GAS
}

fn default_api_min_max_fee_per_gas() -> u64 {
    blokli_api::config::DEFAULT_MIN_MAX_FEE_PER_GAS
}

fn default_api_max_max_fee_per_gas() -> u64 {
    blokli_api::config::DEFAULT_MAX_MAX_FEE_PER_GAS
}

fn default_api_base_fee_headroom_factor() -> f64 {
    blokli_api::config::DEFAULT_BASE_FEE_HEADROOM_FACTOR
}

fn default_sse_keepalive_interval() -> Duration {
    Duration::from_secs(15)
}

fn default_max_query_depth() -> usize {
    8
}

fn default_max_query_complexity() -> usize {
    500
}

fn default_api_database_max_connections() -> u32 {
    10
}

fn default_max_concurrent_snapshots() -> usize {
    8
}

fn default_snapshot_queue_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_max_submitted_transactions() -> usize {
    1024
}

fn default_max_submitted_transactions_per_identity() -> usize {
    64
}

fn default_max_replacements_per_nonce() -> usize {
    3
}

fn default_unmined_timeout() -> Duration {
    Duration::from_secs(45)
}

fn default_transaction_request_timeout() -> Duration {
    Duration::from_secs(30)
}

fn default_safe_inspection_timeout() -> Duration {
    Duration::from_secs(30)
}

fn default_revert_reason_timeout() -> Duration {
    Duration::from_secs(30)
}

fn default_max_concurrent_checks() -> usize {
    16
}

fn default_terminal_transaction_ttl() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}

fn default_max_terminal_transactions() -> usize {
    10_000
}

fn default_max_queued_trace_jobs() -> usize {
    128
}

fn default_max_concurrent_trace_jobs() -> usize {
    2
}

fn default_hopr_action_ttl() -> Duration {
    Duration::from_secs(120)
}

fn default_hopr_invalid_action_threshold() -> u32 {
    3
}

fn default_hopr_invalid_action_cooldown() -> Duration {
    Duration::from_secs(60)
}

fn default_max_indexer_lag() -> u64 {
    10
}

fn default_health_timeout() -> Duration {
    Duration::from_millis(5000)
}

fn default_readiness_check_interval() -> Duration {
    Duration::from_secs(60)
}

fn default_metric_export_interval() -> Duration {
    Duration::from_secs(15)
}

fn default_otlp_signals() -> String {
    "metrics".to_string()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use hopr_types::primitive::primitives::Address;
    use validator::Validate;

    use super::*;

    #[test]
    fn test_contract_overrides_from_hex_strings() {
        let config = r#"
            [contracts]
            token = "0x0101010101010101010101010101010101010101"
            channels = "0x0202020202020202020202020202020202020202"
            announcements = "0x0303030303030303030303030303030303030303"
            module_implementation = "0x0404040404040404040404040404040404040404"
            node_safe_migration = "0x0505050505050505050505050505050505050505"
            node_safe_registry = "0x0606060606060606060606060606060606060606"
            ticket_price_oracle = "0x0707070707070707070707070707070707070707"
            winning_probability_oracle = "0x0808080808080808080808080808080808080808"
            node_stake_factory = "0x0909090909090909090909090909090909090909"
            xhopr_token = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            service_registry = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        "#;

        let config: Config = toml::from_str(config).expect("contracts should accept hex strings");

        assert_eq!(
            config.contracts_override,
            Some(ContractAddresses {
                token: Address::from([1; 20]),
                channels: Address::from([2; 20]),
                announcements: Address::from([3; 20]),
                module_implementation: Address::from([4; 20]),
                node_safe_migration: Address::from([5; 20]),
                node_safe_registry: Address::from([6; 20]),
                ticket_price_oracle: Address::from([7; 20]),
                winning_probability_oracle: Address::from([8; 20]),
                node_stake_factory: Address::from([9; 20]),
                xhopr_token: Address::from([0xaa; 20]),
                curvy_aggregator: Address::default(),
                curvy_vault: Address::default(),
                curvy_portal_factory: Address::default(),
                curvy_shield_router: Address::default(),
                service_registry: Address::from([0xee; 20]),
            })
        );
    }

    /// `service_registry` carries `#[serde(default)]`, so a `[contracts]` block written before
    /// the registry existed must keep parsing. Without the default every deployed override -
    /// including `blokli-client/tests/integration/config-integration-anvil.toml` - would break
    /// on upgrade.
    #[test]
    fn test_contract_overrides_default_the_service_registry_when_absent() {
        let config = r#"
            [contracts]
            token = "0x0101010101010101010101010101010101010101"
            channels = "0x0202020202020202020202020202020202020202"
            announcements = "0x0303030303030303030303030303030303030303"
            module_implementation = "0x0404040404040404040404040404040404040404"
            node_safe_migration = "0x0505050505050505050505050505050505050505"
            node_safe_registry = "0x0606060606060606060606060606060606060606"
            ticket_price_oracle = "0x0707070707070707070707070707070707070707"
            winning_probability_oracle = "0x0808080808080808080808080808080808080808"
            node_stake_factory = "0x0909090909090909090909090909090909090909"
        "#;

        let config: Config = toml::from_str(config).expect("a block without the registry should parse");

        let contracts = config
            .contracts_override
            .expect("the block should still produce an override");

        // The zero address is the "not deployed" sentinel every consumer must skip.
        assert_eq!(contracts.service_registry, Address::default());
        assert_eq!(contracts.xhopr_token, Address::default());
    }

    #[test]
    fn test_contract_overrides_default_to_disabled_curvy_indexing() {
        let config = r#"
            [contracts]
            token = "0x0101010101010101010101010101010101010101"
            channels = "0x0202020202020202020202020202020202020202"
            announcements = "0x0303030303030303030303030303030303030303"
            module_implementation = "0x0404040404040404040404040404040404040404"
            node_safe_migration = "0x0505050505050505050505050505050505050505"
            node_safe_registry = "0x0606060606060606060606060606060606060606"
            ticket_price_oracle = "0x0707070707070707070707070707070707070707"
            winning_probability_oracle = "0x0808080808080808080808080808080808080808"
            node_stake_factory = "0x0909090909090909090909090909090909090909"
            xhopr_token = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        "#;

        let config: Config = toml::from_str(config).expect("legacy contract overrides should remain valid");

        assert_eq!(
            config
                .contracts_override
                .expect("contract overrides should be present")
                .curvy_aggregator,
            Address::default()
        );
    }

    #[test]
    fn test_curvy_aggregator_can_be_configured_independently() {
        let config = r#"
            curvy_aggregator = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        "#;

        let config: Config = toml::from_str(config).expect("Curvy aggregator should accept a hex string");

        assert_eq!(config.curvy_aggregator, Some(Address::from([0xbb; 20])));
        assert!(config.contracts_override.is_none());
    }

    #[test]
    fn test_strict_parsing() {
        // Test unknown top-level field
        let config = r#"
         unknown_field = "bad"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown field");

        // Test unknown nested field
        let config = r#"
         [indexer]
         fast_sync = true
         unknown_indexer_field = "bad"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown nested field");

        // Test invalid type
        let config = r#"
         max_rpc_requests_per_sec = "not_a_number"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on invalid type");
    }

    #[test]
    fn test_sqlite_strict() {
        let config = r#"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
         unknown = "bad"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown sqlite field");
    }

    #[test]
    fn test_postgres_detailed_strict() {
        let config = r#"
         [database]
         type = "postgresql"
         host = "localhost"
         port = 5432
         username = "u"
         password = "p"
         database = "d"
         unknown = "bad"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown postgres detailed field");
    }

    #[test]
    fn test_postgres_url_strict() {
        let config = r#"
         [database]
         type = "postgresql"
         url = "postgresql://..."
         unknown = "bad"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown postgres url field");
    }

    #[test]
    fn test_api_strict() {
        let config = r#"
         [api]
         enabled = true
         unknown_api_field = "bad"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown api field");
    }

    #[test]
    fn test_telemetry_strict() {
        let config = r#"
         [telemetry]
         otlp_endpoint = "http://localhost:4318/v1/metrics"
         unknown_telemetry_field = "bad"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_err(), "Should fail on unknown telemetry field");
    }

    #[test]
    fn test_valid_postgres_config() {
        let config = r#"
         [database]
         type = "postgresql"
         url = "postgres://..."
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_ok(), "Should pass on valid postgres config: {:?}", res.err());
    }

    #[test]
    fn test_valid_config() {
        let config = r#"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_ok(), "Should pass on valid config: {:?}", res.err());
    }

    #[test]
    fn test_api_sse_keepalive_defaults() {
        let config = r#"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert!(cfg.api.sse_keepalive.enabled);
        assert_eq!(cfg.api.sse_keepalive.interval, Duration::from_secs(15));
    }

    #[test]
    fn test_api_sse_keepalive_override() {
        let config = r#"
         [api.sse_keepalive]
         enabled = false
         interval = "5s"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert!(!cfg.api.sse_keepalive.enabled);
        assert_eq!(cfg.api.sse_keepalive.interval, Duration::from_secs(5));
    }

    #[test]
    fn test_config_without_database_section() {
        let config = r#"
         network = "jura-dev"
         rpc_url = "http://localhost:8545"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(
            res.is_ok(),
            "Should allow config without database section: {:?}",
            res.err()
        );

        let cfg = res.unwrap();
        assert!(cfg.database.is_none(), "database should be None when not specified");
    }

    #[test]
    fn test_replacement_cap_defaults_to_three_and_the_example_config_agrees() {
        assert_eq!(TransactionConfig::default().max_replacements_per_nonce, 3);

        let config_content = fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("example-config.toml"))
            .expect("Failed to read example-config.toml");
        let config: Config = toml::from_str(&config_content).expect("Failed to parse example-config.toml");
        assert_eq!(
            config.api.transactions.max_replacements_per_nonce,
            TransactionConfig::default().max_replacements_per_nonce
        );

        let overridden: Config =
            toml::from_str("network = \"jura-dev\"\n[api.transactions]\nmax_replacements_per_nonce = 0\n")
                .expect("Failed to parse config");
        assert_eq!(overridden.api.transactions.max_replacements_per_nonce, 0);
    }

    #[test]
    fn test_load_example_config() {
        let project_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config_path = project_root.join("example-config.toml");

        let config_content = fs::read_to_string(&config_path).expect("Failed to read example-config.toml");

        let config: Config = toml::from_str(&config_content).expect("Failed to parse example-config.toml");

        // Basic verification that values are loaded correctly
        assert_eq!(config.network, Network::JuraDev);

        // Check database config (should be present in example-config.toml)
        match &config.database {
            Some(DatabaseConfig::PostgreSql(pg)) => {
                // Should have a URL configured
                assert!(pg.url.is_some(), "Example config should have URL configured");
            }
            _ => panic!("Example config should have PostgreSQL database section"),
        }

        // Check indexer config
        assert!(config.indexer.fast_sync);
        assert!(!config.indexer.enable_curvy_indexing);
        assert_eq!(config.indexer.subscription.event_bus_capacity, 1000);
        assert!(config.indexer.head_tracking.head_subscription);
        assert_eq!(config.indexer.head_tracking.head_poll_interval, Duration::from_secs(1));
        assert_eq!(config.indexer.confirmation.mode, ConfirmationMode::Depth);
        assert_eq!(config.indexer.confirmation.depth, None);
        assert_eq!(config.indexer.confirmation.max_safe_gap, 32);
        assert!(config.indexer.confirmation.verify_finalized);

        // Check API config
        assert!(config.api.enabled);
        assert_eq!(config.api.bind_address.to_string(), "127.0.0.1:8080");
        assert_eq!(config.api.gas_multiplier, 1.0);
        assert_eq!(config.api.max_query_depth, 8);
        assert_eq!(config.api.max_query_complexity, 500);

        // Transaction monitor limits documented in the example
        assert_eq!(config.api.transactions.unmined_timeout, Duration::from_secs(45));
        assert_eq!(config.api.transactions.request_timeout, Duration::from_secs(30));
        assert_eq!(config.api.transactions.safe_inspection_timeout, Duration::from_secs(30));
        assert_eq!(config.api.transactions.revert_reason_timeout, Duration::from_secs(30));
        assert_eq!(config.api.transactions.max_concurrent_checks, 16);

        assert!(config.telemetry.otlp_endpoint.is_some());
        assert_eq!(config.telemetry.metric_export_interval, Duration::from_secs(60));
        assert_eq!(config.telemetry.otlp_signals, "metrics");
    }

    const MONITOR_LIMITS_DB: &str = r#"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
    "#;

    #[test]
    fn test_transaction_monitor_limits_default_when_absent() {
        let config: Config = toml::from_str(MONITOR_LIMITS_DB).expect("config parses");
        let tx = &config.api.transactions;
        assert_eq!(tx.unmined_timeout, Duration::from_secs(45));
        assert_eq!(TransactionConfig::default().unmined_timeout, tx.unmined_timeout);
        let observed = (
            tx.request_timeout,
            tx.safe_inspection_timeout,
            tx.revert_reason_timeout,
            tx.max_concurrent_checks,
        );
        assert_eq!(
            observed,
            (
                Duration::from_secs(30),
                Duration::from_secs(30),
                Duration::from_secs(30),
                16
            )
        );
        // An omitted rate limit stays `None`, which resolves to the 100 req/s default downstream.
        assert_eq!(config.max_rpc_requests_per_sec, None);

        // The serde defaults and `Default` must agree.
        let default = TransactionConfig::default();
        assert_eq!(default.request_timeout, tx.request_timeout);
        assert_eq!(default.max_concurrent_checks, tx.max_concurrent_checks);
    }

    #[test]
    fn test_transaction_monitor_limits_are_parsed() {
        let config: Config = toml::from_str(&format!(
            r#"
            {MONITOR_LIMITS_DB}
            [api.transactions]
            unmined_timeout = "20s"
            request_timeout = "5s"
            safe_inspection_timeout = "1m"
            revert_reason_timeout = "250ms"
            max_concurrent_checks = 4
            "#
        ))
        .expect("config parses");
        let tx = &config.api.transactions;
        assert_eq!(tx.unmined_timeout, Duration::from_secs(20));
        assert_eq!(tx.request_timeout, Duration::from_secs(5));
        assert_eq!(tx.safe_inspection_timeout, Duration::from_secs(60));
        assert_eq!(tx.revert_reason_timeout, Duration::from_millis(250));
        assert_eq!(tx.max_concurrent_checks, 4);
    }

    #[test]
    fn test_transaction_monitor_limits_reject_invalid_values() {
        let invalid = [
            r#"request_timeout = "soon""#,
            r#"unmined_timeout = "soon""#,
            r#"max_concurrent_checks = -1"#,
            r#"max_concurrent_checks = "many""#,
        ];
        for entry in invalid {
            let parsed: Result<Config, _> =
                toml::from_str(&format!("{MONITOR_LIMITS_DB}\n[api.transactions]\n{entry}\n"));
            assert!(parsed.is_err(), "{entry} must not parse");
        }
    }

    #[test]
    fn test_partial_indexer_config() {
        // Only set fast_sync, all other fields should use defaults
        let config = r#"
         [indexer]
         fast_sync = false
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_ok(), "Should allow partial indexer config: {:?}", res.err());

        let cfg = res.unwrap();
        assert!(!cfg.indexer.fast_sync);
        assert!(!cfg.indexer.enable_logs_snapshot); // Default
        assert!(!cfg.indexer.enable_curvy_indexing); // Default
        assert_eq!(cfg.indexer.subscription.event_bus_capacity, 1000); // Default
        assert!(cfg.indexer.head_tracking.head_subscription); // Default
        assert_eq!(cfg.indexer.head_tracking.head_poll_interval, Duration::from_secs(1)); // Default
        assert_eq!(cfg.indexer.confirmation.mode, ConfirmationMode::Depth);
        assert_eq!(cfg.indexer.confirmation.depth, None); // Network-specific default
        assert_eq!(cfg.indexer.confirmation.max_safe_gap, 32); // Default
        assert!(cfg.indexer.confirmation.verify_finalized); // Default
    }

    #[test]
    fn test_indexer_head_tracking_and_confirmation_config() {
        let config = r#"
         [indexer.head_tracking]
         head_subscription = false
         head_poll_interval = "2s"
         [indexer.confirmation]
         mode = "safe_or_depth"
         depth = 5
         max_safe_gap = 20
         verify_finalized = false
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;

        let cfg: Config = toml::from_str(config).expect("head tracking and confirmation should parse");
        assert!(!cfg.indexer.head_tracking.head_subscription);
        assert_eq!(cfg.indexer.head_tracking.head_poll_interval, Duration::from_secs(2));
        assert_eq!(cfg.indexer.confirmation.mode, ConfirmationMode::SafeOrDepth);
        assert_eq!(cfg.indexer.confirmation.depth, Some(5));
        assert_eq!(cfg.indexer.confirmation.max_safe_gap, 20);
        assert!(!cfg.indexer.confirmation.verify_finalized);
        assert!(cfg.indexer.validate().is_ok());
    }

    #[test]
    fn test_rpc_ws_url_validation_and_redaction() {
        let mut cfg: Config = toml::from_str(
            r#"
            rpc_url = "https://rpc.example.com"
            rpc_ws_url = "wss://user:pass@rpc.example.com:8443/secret?token=abc"
        "#,
        )
        .expect("config with rpc_ws_url should parse");
        cfg.validate().expect("ws and wss URLs should validate");

        let redacted = cfg.display_redacted();
        assert!(redacted.contains("rpc_url: https://rpc.example.com"));
        assert!(redacted.contains("rpc_ws_url: wss://rpc.example.com:8443/REDACTED"));

        cfg.rpc_ws_url = Some("http://rpc.example.com".to_string());
        assert!(cfg.validate().is_err(), "http must not be accepted as a WebSocket URL");
    }

    #[test]
    fn test_expected_block_time_defaults_to_network() {
        let cfg: Config = toml::from_str(r#"network = "anvil-localhost""#).expect("config should parse");
        assert_eq!(cfg.expected_block_time_ms, None);
        cfg.validate().expect("an unset expected_block_time_ms should validate");
        assert_eq!(cfg.expected_block_time(), Duration::from_secs(1));
        assert_eq!(cfg.expected_block_time_secs(), 1);
    }

    #[test]
    fn test_expected_block_time_ms_overrides_network() {
        let cfg: Config = toml::from_str(
            r#"
            network = "anvil-localhost"
            expected_block_time_ms = 2500
        "#,
        )
        .expect("config should parse");
        cfg.validate()
            .expect("a positive expected_block_time_ms should validate");
        assert_eq!(cfg.expected_block_time(), Duration::from_millis(2500));
        assert_eq!(cfg.expected_block_time_secs(), 3);
    }

    #[test]
    fn test_expected_block_time_ms_whole_seconds_are_not_rounded() {
        let cfg: Config = toml::from_str("expected_block_time_ms = 2000").expect("config should parse");
        assert_eq!(cfg.expected_block_time_secs(), 2);
    }

    #[test]
    fn test_expected_block_time_ms_rejects_values_below_the_minimum() {
        for value in [0, MIN_EXPECTED_BLOCK_TIME_MS - 1] {
            let cfg: Config =
                toml::from_str(&format!("expected_block_time_ms = {value}")).expect("config should parse");
            let error = cfg
                .validate()
                .expect_err("a too small value must be rejected")
                .to_string();
            assert!(
                error.contains("expected_block_time_ms must be between 100 and 60000 milliseconds"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_expected_block_time_ms_rejects_values_above_the_maximum() {
        let cfg: Config = toml::from_str(&format!("expected_block_time_ms = {}", MAX_EXPECTED_BLOCK_TIME_MS + 1))
            .expect("config should parse");
        let error = cfg
            .validate()
            .expect_err("a too large value must be rejected")
            .to_string();
        assert!(
            error.contains("expected_block_time_ms must be between 100 and 60000 milliseconds"),
            "{error}"
        );
    }

    #[test]
    fn test_expected_block_time_ms_accepts_the_bounds() {
        for value in [MIN_EXPECTED_BLOCK_TIME_MS, 2500, MAX_EXPECTED_BLOCK_TIME_MS] {
            let cfg: Config =
                toml::from_str(&format!("expected_block_time_ms = {value}")).expect("config should parse");
            cfg.validate().expect("a value in the accepted range should validate");
        }
    }

    #[test]
    fn test_expected_block_time_ms_rejects_invalid_values() {
        assert!(toml::from_str::<Config>("expected_block_time_ms = 2.5").is_err());
        assert!(toml::from_str::<Config>("expected_block_time_ms = -1").is_err());
        assert!(toml::from_str::<Config>(r#"expected_block_time_ms = "fast""#).is_err());
    }

    #[test]
    fn test_rpc_ws_url_is_optional() {
        let cfg: Config =
            toml::from_str(r#"rpc_url = "https://rpc.example.com""#).expect("config without rpc_ws_url should parse");
        assert!(cfg.rpc_ws_url.is_none());
        cfg.validate().expect("an absent rpc_ws_url should validate");
    }

    #[test]
    fn test_parsed_rpc_ws_url() {
        let mut cfg = Config::default();
        assert_eq!(cfg.parsed_rpc_ws_url(), Ok(None));

        cfg.rpc_ws_url = Some("   ".to_string());
        assert_eq!(cfg.parsed_rpc_ws_url(), Ok(None));

        cfg.rpc_ws_url = Some(" wss://rpc.example.com/ws ".to_string());
        assert_eq!(
            cfg.parsed_rpc_ws_url(),
            Ok(Some(Url::parse("wss://rpc.example.com/ws").expect("test URL is valid")))
        );

        cfg.rpc_ws_url = Some("not a url".to_string());
        assert!(cfg.parsed_rpc_ws_url().is_err());
    }

    #[test]
    fn test_indexer_confirmation_rejects_invalid_values() {
        let invalid = [
            r#"mode = "unknown""#,
            r#"depth = 0"#,
            r#"depth = 101"#,
            r#"max_safe_gap = 0"#,
        ];

        for entry in invalid {
            let config = format!(
                "[indexer.confirmation]\n{entry}\n[database]\ntype = \"sqlite\"\nindex_path = \":memory:\"\nlogs_path \
                 = \":memory:\"\n"
            );
            let parsed: Result<Config, _> = toml::from_str(&config);
            let rejected = match parsed {
                Err(_) => true,
                Ok(cfg) => cfg.indexer.validate().is_err(),
            };
            assert!(rejected, "{entry} must be rejected");
        }

        let zero_interval = r#"
         [indexer.head_tracking]
         head_poll_interval = "0s"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(zero_interval).expect("zero interval should parse");
        assert!(cfg.indexer.validate().is_err(), "zero poll interval must be rejected");
    }

    #[test]
    fn test_indexer_logs_snapshot_sha256() {
        let config = r#"
         [indexer]
         enable_logs_snapshot = true
         logs_snapshot_url = "https://example.com/logs-snapshot.tar.xz"
         logs_snapshot_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("config with logs_snapshot_sha256 should parse");
        assert_eq!(
            cfg.indexer.logs_snapshot_sha256.as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
    }

    #[test]
    fn test_indexer_validate_requires_logs_snapshot_sha256() {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        assert!(IndexerConfig::default().validate().is_ok(), "defaults need no digest");

        let enabled = IndexerConfig {
            enable_logs_snapshot: true,
            logs_snapshot_url: Some("https://example.com/logs-snapshot.tar.xz".to_string()),
            ..Default::default()
        };
        let error = enabled
            .validate()
            .expect_err("enabled snapshot without digest must fail");
        assert!(error.contains("indexer.logs_snapshot_sha256"), "{error}");

        let url_only = IndexerConfig {
            logs_snapshot_url: Some("https://example.com/logs-snapshot.tar.xz".to_string()),
            ..Default::default()
        };
        let error = url_only.validate().expect_err("snapshot URL without digest must fail");
        assert!(error.contains("indexer.logs_snapshot_sha256"), "{error}");

        let malformed = IndexerConfig {
            logs_snapshot_sha256: Some("abc".to_string()),
            ..url_only.clone()
        };
        let error = malformed.validate().expect_err("malformed digest must fail");
        assert!(error.contains("indexer.logs_snapshot_sha256"), "{error}");

        let valid = IndexerConfig {
            logs_snapshot_sha256: Some(digest.to_string()),
            ..enabled
        };
        assert!(valid.validate().is_ok());
    }

    #[test]
    fn test_partial_api_config() {
        // Only set enabled, all other fields should use defaults
        let config = r#"
         [api]
         enabled = false
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_ok(), "Should allow partial api config: {:?}", res.err());

        let cfg = res.unwrap();
        assert!(!cfg.api.enabled);
        assert!(!cfg.api.playground_enabled); // Default
        assert_eq!(cfg.api.bind_address.to_string(), "127.0.0.1:8080"); // Default
        assert_eq!(cfg.api.gas_multiplier, 1.0); // Default
        assert_eq!(cfg.api.min_priority_fee_per_gas, 100); // Default
        assert_eq!(cfg.api.max_priority_fee_per_gas, 1_000_000_000); // Default
        assert_eq!(cfg.api.min_max_fee_per_gas, 500_000_000); // Default
        assert_eq!(cfg.api.max_max_fee_per_gas, 1_000_000_000); // Default
        assert_eq!(cfg.api.base_fee_headroom_factor, 8.0); // Default
        assert_eq!(cfg.api.health.max_indexer_lag, 10); // Default
        assert_eq!(cfg.api.health.timeout, Duration::from_millis(5000)); // Default
        assert!(cfg.database.is_some()); // Database was provided
    }

    #[test]
    fn test_api_gas_multiplier_override() {
        let config = r#"
         [api]
         gas_multiplier = 1.5
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert_eq!(cfg.api.gas_multiplier, 1.5);
    }

    #[test]
    fn test_api_gas_fee_policy_override() {
        let config = r#"
         [api]
         min_priority_fee_per_gas = 100000000
         max_priority_fee_per_gas = 200000000
         min_max_fee_per_gas = 1000000000
         max_max_fee_per_gas = 3000000000
         base_fee_headroom_factor = 4.5
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert_eq!(cfg.api.min_priority_fee_per_gas, 100_000_000);
        assert_eq!(cfg.api.max_priority_fee_per_gas, 200_000_000);
        assert_eq!(cfg.api.min_max_fee_per_gas, 1_000_000_000);
        assert_eq!(cfg.api.max_max_fee_per_gas, 3_000_000_000);
        assert_eq!(cfg.api.base_fee_headroom_factor, 4.5);
    }

    #[test]
    fn test_api_graphql_limits_defaults() {
        let config = r#"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert_eq!(cfg.api.max_query_depth, 8);
        assert_eq!(cfg.api.max_query_complexity, 500);
    }

    #[test]
    fn test_api_graphql_limits_override() {
        let config = r#"
         [api]
         max_query_depth = 4
         max_query_complexity = 200
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert_eq!(cfg.api.max_query_depth, 4);
        assert_eq!(cfg.api.max_query_complexity, 200);
    }

    #[test]
    fn test_api_database_and_snapshot_limits_defaults() {
        let config = r#"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert_eq!(cfg.api.database_max_connections, 10);
        assert_eq!(cfg.api.max_concurrent_snapshots, 8);
        assert_eq!(cfg.api.snapshot_queue_timeout, Duration::from_secs(10));
    }

    #[test]
    fn test_api_database_and_snapshot_limits_override() {
        let config = r#"
         [api]
         database_max_connections = 20
         max_concurrent_snapshots = 4
         snapshot_queue_timeout = "3s"
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let cfg: Config = toml::from_str(config).expect("Failed to parse config");
        assert_eq!(cfg.api.database_max_connections, 20);
        assert_eq!(cfg.api.max_concurrent_snapshots, 4);
        assert_eq!(cfg.api.snapshot_queue_timeout, Duration::from_secs(3));
    }

    #[test]
    fn test_api_database_and_snapshot_limits_reject_zero() {
        let database_zero = Config {
            api: ApiConfig {
                database_max_connections: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let error = database_zero
            .validate()
            .expect_err("api.database_max_connections = 0 must be rejected");
        assert!(error.to_string().contains("database_max_connections"), "{error}");

        let snapshots_zero = Config {
            api: ApiConfig {
                max_concurrent_snapshots: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let error = snapshots_zero
            .validate()
            .expect_err("api.max_concurrent_snapshots = 0 must be rejected");
        assert!(error.to_string().contains("max_concurrent_snapshots"), "{error}");
    }

    #[test]
    fn test_api_database_and_snapshot_limits_accept_defaults() {
        Config::default()
            .validate()
            .expect("the default API pool and snapshot limits must be accepted");
    }

    #[test]
    fn test_api_database_and_snapshot_limits_are_displayed() {
        let display = Config::default().display_redacted();

        assert!(display.contains("  api.database_max_connections: 10\n"));
        assert!(display.contains("  api.max_concurrent_snapshots: 8\n"));
        assert!(display.contains("  api.snapshot_queue_timeout: 10s\n"));
    }

    #[test]
    fn test_only_postgresql_gets_a_dedicated_api_pool() {
        let postgresql: DatabaseConfig = toml::from_str(
            r#"
            type = "postgresql"
            url = "postgres://user:pw@localhost:5432/db"
        "#,
        )
        .expect("Failed to parse PostgreSQL config");
        let sqlite: DatabaseConfig = toml::from_str(
            r#"
            type = "sqlite"
            index_path = "data/index.db"
            logs_path = "data/logs.db"
        "#,
        )
        .expect("Failed to parse SQLite config");

        assert!(postgresql.supports_dedicated_api_pool());
        assert!(!sqlite.supports_dedicated_api_pool());
    }

    #[test]
    fn test_pool_application_name_uses_role_and_hostname() {
        temp_env::with_var("HOSTNAME", Some("bloklid-canary-7d9f8-x2k4q"), || {
            assert_eq!(
                pool_application_name(PoolRole::Indexer),
                "bloklid-indexer@bloklid-canary-7d9f8-x2k4q"
            );
            assert_eq!(
                pool_application_name(PoolRole::Api),
                "bloklid-api@bloklid-canary-7d9f8-x2k4q"
            );
        });
    }

    #[test]
    fn test_pool_application_name_without_hostname_is_the_role() {
        temp_env::with_var("HOSTNAME", None::<&str>, || {
            assert_eq!(pool_application_name(PoolRole::Api), "bloklid-api");
        });
    }

    #[test]
    fn test_pool_application_name_fits_the_postgresql_identifier_limit() {
        let hostname = "h".repeat(200);

        temp_env::with_var("HOSTNAME", Some(hostname.as_str()), || {
            let name = pool_application_name(PoolRole::Indexer);

            assert_eq!(name.len(), 63);
            assert!(name.starts_with("bloklid-indexer@hhh"));
        });
    }

    #[test]
    fn test_partial_subscription_config() {
        // Only set event_bus_capacity, other fields should use defaults
        let config = r#"
         [indexer.subscription]
         event_bus_capacity = 500
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_ok(), "Should allow partial subscription config: {:?}", res.err());

        let cfg = res.unwrap();
        assert_eq!(cfg.indexer.subscription.event_bus_capacity, 500);
        assert_eq!(cfg.indexer.subscription.shutdown_signal_capacity, 10); // Default
    }

    #[test]
    fn test_partial_safe_tx_prefetch_config() {
        // Only set batch_size; concurrency must fall back to its default.
        let config = r#"
         [indexer.safe_tx_prefetch]
         batch_size = 32
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        assert!(res.is_ok(), "Should allow partial prefetch config: {:?}", res.err());

        let cfg = res.unwrap();
        assert_eq!(cfg.indexer.safe_tx_prefetch.batch_size, 32);
        assert_eq!(cfg.indexer.safe_tx_prefetch.concurrency, 8); // Default
    }

    #[test]
    fn test_safe_tx_prefetch_config_rejects_unknown_fields() {
        // `SafeTxPrefetchConfig` is `deny_unknown_fields`, so a misspelled key must fail loudly
        // rather than being ignored and leaving the setting at its default.
        let config = r#"
         [indexer.safe_tx_prefetch]
         batch_size = 32
         concurrancy = 4
         [database]
         type = "sqlite"
         index_path = ":memory:"
         logs_path = ":memory:"
     "#;
        let res: Result<Config, _> = toml::from_str(config);
        let error = res.expect_err("an unknown prefetch field must be rejected").to_string();
        assert!(
            error.contains("concurrancy"),
            "error should name the offending key: {error}"
        );
    }

    #[test]
    fn test_postgres_config_debug_redacts_password_field() {
        let config = PostgreSqlConfig {
            url: None,
            host: Some("localhost".to_string()),
            port: Some(5432),
            username: Some("blokli".to_string()),
            password: Some("do-not-log-this-password".to_string()),
            database: Some("blokli".to_string()),
            max_connections: 10,
        };

        let debug_output = format!("{config:?}");

        assert!(!debug_output.contains("do-not-log-this-password"));
        assert!(debug_output.contains("REDACTED"));
    }

    #[test]
    fn test_postgres_config_debug_redacts_password_in_url() {
        let config = PostgreSqlConfig {
            url: Some("postgresql://blokli:do-not-log-this-password@localhost:5432/blokli".to_string()),
            host: None,
            port: None,
            username: None,
            password: None,
            database: None,
            max_connections: 10,
        };

        let debug_output = format!("{config:?}");

        assert!(!debug_output.contains("do-not-log-this-password"));
        assert!(debug_output.contains("postgresql://REDACTED:REDACTED@localhost:5432/blokli"));
    }

    #[test]
    fn test_postgres_config_debug_redacts_password_in_url_query() {
        let config = PostgreSqlConfig {
            url: Some("postgresql://localhost:5432/blokli?password=do-not-log-this-password".to_string()),
            host: None,
            port: None,
            username: None,
            password: None,
            database: None,
            max_connections: 10,
        };

        let debug_output = format!("{config:?}");

        assert!(!debug_output.contains("do-not-log-this-password"));
        assert!(debug_output.contains("?REDACTED"));
    }
}
