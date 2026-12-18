use std::{ffi::OsString, path::PathBuf};

use ::config as config_rs;
use blokli_api::schema::GasFeePolicy;
use blokli_chain_types::{AlloyAddressExt, ChainConfig};
use clap::{Parser, Subcommand};
use hopr_types::primitive::primitives::Address;
use validator::Validate;

use crate::{
    config::Config,
    errors::{self, BloklidError, ConfigError},
    historical_bindings::resolve_stake_factory,
    network::Network,
};

#[derive(Debug, Parser)]
#[command(
    name = "bloklid",
    about = "Daemon for indexing HOPR on-chain events and executing HOPR-related on-chain transactions",
    version = crate::constants::APP_VERSION_COERCED
)]
pub(crate) struct Args {
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count, global = true)]
    pub(crate) verbose: u8,

    #[arg(
        short = 'c',
        long = "config",
        value_name = "FILE",
        global = true,
        help = "Path to the configuration file. Overridden by BLOKLI_CONFIG_PATH. If neither is set, uses \
                /etc/bloklid/bloklid.toml (if present)."
    )]
    pub(crate) config: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum Command {
    GenerateConfig {
        #[arg(value_name = "FILE")]
        output: PathBuf,
    },
    ExportLogsSnapshot {
        #[arg(value_name = "FILE")]
        output: PathBuf,
    },
}

pub(crate) fn generate_config_template() -> String {
    include_str!("../example-config.toml").to_string()
}

fn verbosity_from_arg(arg: &OsString) -> u8 {
    let Some(arg) = arg.to_str() else {
        return 0;
    };

    if arg == "--verbose" || arg == "-v" {
        return 1;
    }

    if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].chars().all(|value| value == 'v') {
        return u8::try_from(arg.len() - 1).unwrap_or(u8::MAX);
    }

    0
}

fn peek_verbosity_from_args<I>(args: I) -> u8
where
    I: IntoIterator<Item = OsString>,
{
    args.into_iter()
        .skip(1)
        .map(|arg| verbosity_from_arg(&arg))
        .fold(0u8, u8::saturating_add)
}

pub(crate) fn peek_verbosity_from_env_args() -> u8 {
    peek_verbosity_from_args(std::env::args_os())
}

impl Args {
    pub(crate) fn load_config(&self, use_default: bool) -> errors::Result<Config> {
        let mut builder = config_rs::Config::builder();

        let env_mappings = [
            ("BLOKLI_DATA_DIRECTORY", "data_directory"),
            ("BLOKLI_NETWORK", "network"),
            ("BLOKLI_RPC_URL", "rpc_url"),
            ("BLOKLI_RPC_WS_URL", "rpc_ws_url"),
            ("BLOKLI_MAX_RPC_REQUESTS_PER_SEC", "max_rpc_requests_per_sec"),
            ("BLOKLI_MAX_BLOCK_RANGE", "max_block_range"),
            ("BLOKLI_EXPECTED_BLOCK_TIME_MS", "expected_block_time_ms"),
            (
                "BLOKLI_INDEXER_SAFE_TX_PREFETCH_BATCH_SIZE",
                "indexer.safe_tx_prefetch.batch_size",
            ),
            (
                "BLOKLI_INDEXER_SAFE_TX_PREFETCH_CONCURRENCY",
                "indexer.safe_tx_prefetch.concurrency",
            ),
            ("BLOKLI_BLOCK_RANGE_REPROBE_INTERVAL", "block_range_reprobe_interval"),
            ("BLOKLI_CURVY_AGGREGATOR", "curvy_aggregator"),
            ("DATABASE_URL", "database.url"),
            ("PGHOST", "database.host"),
            ("POSTGRES_HOST", "database.host"),
            ("PGPORT", "database.port"),
            ("POSTGRES_PORT", "database.port"),
            ("PGUSER", "database.username"),
            ("POSTGRES_USER", "database.username"),
            ("PGPASSWORD", "database.password"),
            ("POSTGRES_PASSWORD", "database.password"),
            ("PGDATABASE", "database.database"),
            ("POSTGRES_DB", "database.database"),
            ("BLOKLI_DATABASE_TYPE", "database.type"),
            ("BLOKLI_DATABASE_URL", "database.url"),
            ("BLOKLI_DATABASE_HOST", "database.host"),
            ("BLOKLI_DATABASE_PORT", "database.port"),
            ("BLOKLI_DATABASE_USERNAME", "database.username"),
            ("BLOKLI_DATABASE_PASSWORD", "database.password"),
            ("BLOKLI_DATABASE_DATABASE", "database.database"),
            ("BLOKLI_DATABASE_MAX_CONNECTIONS", "database.max_connections"),
            ("BLOKLI_DATABASE_INDEX_PATH", "database.index_path"),
            ("BLOKLI_DATABASE_LOGS_PATH", "database.logs_path"),
            ("BLOKLI_INDEXER_FAST_SYNC", "indexer.fast_sync"),
            ("BLOKLI_INDEXER_ENABLE_LOGS_SNAPSHOT", "indexer.enable_logs_snapshot"),
            ("BLOKLI_INDEXER_ENABLE_CURVY_INDEXING", "indexer.enable_curvy_indexing"),
            ("BLOKLI_INDEXER_LOGS_SNAPSHOT_URL", "indexer.logs_snapshot_url"),
            ("BLOKLI_INDEXER_LOGS_SNAPSHOT_SHA256", "indexer.logs_snapshot_sha256"),
            (
                "BLOKLI_INDEXER_HEAD_TRACKING_HEAD_SUBSCRIPTION",
                "indexer.head_tracking.head_subscription",
            ),
            (
                "BLOKLI_INDEXER_HEAD_TRACKING_HEAD_POLL_INTERVAL",
                "indexer.head_tracking.head_poll_interval",
            ),
            ("BLOKLI_INDEXER_CONFIRMATION_MODE", "indexer.confirmation.mode"),
            ("BLOKLI_INDEXER_CONFIRMATION_DEPTH", "indexer.confirmation.depth"),
            (
                "BLOKLI_INDEXER_CONFIRMATION_MAX_SAFE_GAP",
                "indexer.confirmation.max_safe_gap",
            ),
            (
                "BLOKLI_INDEXER_CONFIRMATION_VERIFY_FINALIZED",
                "indexer.confirmation.verify_finalized",
            ),
            (
                "BLOKLI_INDEXER_SUBSCRIPTION_EVENT_BUS_CAPACITY",
                "indexer.subscription.event_bus_capacity",
            ),
            (
                "BLOKLI_INDEXER_SUBSCRIPTION_SHUTDOWN_SIGNAL_CAPACITY",
                "indexer.subscription.shutdown_signal_capacity",
            ),
            ("BLOKLI_API_ENABLED", "api.enabled"),
            ("BLOKLI_API_BIND_ADDRESS", "api.bind_address"),
            ("BLOKLI_API_PLAYGROUND_ENABLED", "api.playground_enabled"),
            ("BLOKLI_API_GAS_MULTIPLIER", "api.gas_multiplier"),
            ("BLOKLI_API_MIN_PRIORITY_FEE_PER_GAS", "api.min_priority_fee_per_gas"),
            ("BLOKLI_API_MAX_PRIORITY_FEE_PER_GAS", "api.max_priority_fee_per_gas"),
            ("BLOKLI_API_MIN_MAX_FEE_PER_GAS", "api.min_max_fee_per_gas"),
            ("BLOKLI_API_MAX_MAX_FEE_PER_GAS", "api.max_max_fee_per_gas"),
            ("BLOKLI_API_BASE_FEE_HEADROOM_FACTOR", "api.base_fee_headroom_factor"),
            (
                "BLOKLI_API_TRANSACTIONS_MAX_SUBMITTED_TRANSACTIONS",
                "api.transactions.max_submitted_transactions",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_MAX_SUBMITTED_TRANSACTIONS_PER_IDENTITY",
                "api.transactions.max_submitted_transactions_per_identity",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_TERMINAL_TRANSACTION_TTL",
                "api.transactions.terminal_transaction_ttl",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_UNMINED_TIMEOUT",
                "api.transactions.unmined_timeout",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_MAX_TERMINAL_TRANSACTIONS",
                "api.transactions.max_terminal_transactions",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_MAX_QUEUED_TRACE_JOBS",
                "api.transactions.max_queued_trace_jobs",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_MAX_CONCURRENT_TRACE_JOBS",
                "api.transactions.max_concurrent_trace_jobs",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_ENABLE_REVERT_REASON_TRACING",
                "api.transactions.enable_revert_reason_tracing",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_ENABLE_HOPR_ACTION_VALIDATION",
                "api.transactions.enable_hopr_action_validation",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_HOPR_ACTION_TTL",
                "api.transactions.hopr_action_ttl",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_HOPR_INVALID_ACTION_THRESHOLD",
                "api.transactions.hopr_invalid_action_threshold",
            ),
            (
                "BLOKLI_API_TRANSACTIONS_HOPR_INVALID_ACTION_COOLDOWN",
                "api.transactions.hopr_invalid_action_cooldown",
            ),
            ("BLOKLI_API_SSE_KEEPALIVE_ENABLED", "api.sse_keepalive.enabled"),
            ("BLOKLI_API_SSE_KEEPALIVE_INTERVAL", "api.sse_keepalive.interval"),
            ("BLOKLI_API_HEALTH_MAX_INDEXER_LAG", "api.health.max_indexer_lag"),
            ("BLOKLI_API_HEALTH_TIMEOUT", "api.health.timeout"),
            (
                "BLOKLI_API_HEALTH_READINESS_CHECK_INTERVAL",
                "api.health.readiness_check_interval",
            ),
            ("BLOKLI_METRIC_EXPORT_INTERVAL", "telemetry.metric_export_interval"),
            ("BLOKLI_OTLP_ENDPOINT", "telemetry.otlp_endpoint"),
            ("BLOKLI_OTLP_SIGNALS", "telemetry.otlp_signals"),
        ];

        // Precedence: BLOKLI_CONFIG_PATH (optional) > -c flag > /etc/bloklid/bloklid.toml (if present).
        let env_config_path = std::env::var("BLOKLI_CONFIG_PATH")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);

        let effective_config = env_config_path.clone().or_else(|| self.config.clone()).or_else(|| {
            if !use_default {
                return None;
            }
            let path = PathBuf::from("/etc/bloklid/bloklid.toml");
            path.exists().then_some(path)
        });

        if let Some(config_path) = &effective_config {
            let source = if env_config_path.is_some() {
                "BLOKLI_CONFIG_PATH"
            } else if self.config.is_some() {
                "-c flag"
            } else {
                "default"
            };
            tracing::info!(
                path = %config_path.display(),
                source,
                exists = config_path.exists(),
                "config file"
            );
            builder = builder.add_source(config_rs::File::from(config_path.clone()));
        } else if use_default {
            tracing::warn!("no configuration file specified; using defaults and environment variables");
        } else {
            return Err(ConfigError::NoConfiguration.into());
        }

        let boolean_keys = [
            "indexer.fast_sync",
            "indexer.enable_logs_snapshot",
            "indexer.enable_curvy_indexing",
            "indexer.head_tracking.head_subscription",
            "indexer.confirmation.verify_finalized",
            "api.enabled",
            "api.playground_enabled",
            "api.transactions.enable_revert_reason_tracing",
            "api.transactions.enable_hopr_action_validation",
            "api.sse_keepalive.enabled",
        ];

        // Values that must stay strings even when they look numeric (e.g. an all-digit SHA-256 digest).
        let string_keys = ["indexer.logs_snapshot_url", "indexer.logs_snapshot_sha256"];

        for (env_var, config_key) in env_mappings {
            if let Ok(val) = std::env::var(env_var) {
                let override_val: config_rs::Value = if string_keys.contains(&config_key) {
                    val.into()
                } else if boolean_keys.contains(&config_key) {
                    if let Ok(flag) = val.parse::<bool>() {
                        flag.into()
                    } else if let Ok(num) = val.parse::<u64>() {
                        (num != 0).into()
                    } else {
                        val.into()
                    }
                } else if let Ok(num) = val.parse::<u64>() {
                    num.into()
                } else if let Ok(num) = val.parse::<f64>() {
                    num.into()
                } else if let Ok(flag) = val.parse::<bool>() {
                    flag.into()
                } else {
                    val.into()
                };

                builder = builder
                    .set_override(config_key, override_val)
                    .map_err(|error| ConfigError::Parse(error.to_string()))?;
            }
        }

        let config_rs_config = builder.build().map_err(|error| ConfigError::Parse(error.to_string()))?;

        let mut config: Config = config_rs_config
            .try_deserialize()
            .map_err(|error| ConfigError::Parse(error.to_string()))?;

        blokli_api::config::validate_fee_settings(
            config.api.gas_multiplier,
            GasFeePolicy {
                min_priority_fee_per_gas: u128::from(config.api.min_priority_fee_per_gas),
                max_priority_fee_per_gas: u128::from(config.api.max_priority_fee_per_gas),
                min_max_fee_per_gas: u128::from(config.api.min_max_fee_per_gas),
                max_max_fee_per_gas: u128::from(config.api.max_max_fee_per_gas),
                base_fee_headroom_factor: config.api.base_fee_headroom_factor,
            },
        )
        .map_err(ConfigError::Parse)?;

        if config
            .telemetry
            .otlp_endpoint
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
            && config.telemetry.metric_export_interval.is_zero()
        {
            return Err(
                ConfigError::Parse("telemetry.metric_export_interval must be greater than 0".to_string()).into(),
            );
        }

        if config.database.is_none() {
            return Err(ConfigError::NoDatabaseConfiguration.into());
        }

        config.validate().map_err(ConfigError::Validation)?;

        let network_config = config.network.resolve().ok_or_else(|| {
            BloklidError::NonSpecific(format!(
                "Network '{}' is not defined in hopr-bindings.\n\nSupported networks: {}",
                config.network,
                Network::all_names().join(", ")
            ))
        })?;

        if config.indexer.enable_logs_snapshot && !config.indexer.additional_node_stake_factory_releases.is_empty() {
            return Err(BloklidError::NonSpecific(
                "indexer.enable_logs_snapshot cannot be combined with indexer.additional_node_stake_factory_releases: \
                 a logs snapshot does not cover the additional StakeFactory deployments. Disable the snapshot and \
                 sync from scratch."
                    .to_string(),
            ));
        }

        let mut additional_stake_factory_deployments = Vec::new();
        for release in &config.indexer.additional_node_stake_factory_releases {
            let deployment = resolve_stake_factory(release, config.network.as_str()).ok_or_else(|| {
                BloklidError::NonSpecific(format!(
                    "Historical contracts release '{}' is not supported for network '{}': the catalog of historical \
                     releases is empty unless an exactly pinned `hopr-bindings` alias is added (see README, 'Adding a \
                     historical StakeFactory release')",
                    release, config.network
                ))
            })?;

            if deployment.chain_id != network_config.chain_id {
                return Err(BloklidError::NonSpecific(format!(
                    "Historical contracts release '{}' resolves network '{}' to chain ID {}, expected {}",
                    release, config.network, deployment.chain_id, network_config.chain_id
                )));
            }
            if deployment.address == Address::default() {
                return Err(ConfigError::Parse(format!(
                    "Historical contracts release '{}' resolves network '{}' to the zero StakeFactory address",
                    release, config.network
                ))
                .into());
            }

            additional_stake_factory_deployments.push(deployment);
        }

        let indexer_start_block_number = additional_stake_factory_deployments
            .iter()
            .map(|deployment| deployment.indexer_start_block_number)
            .fold(network_config.indexer_start_block_number, u32::min);

        let chain_config = ChainConfig {
            chain_id: network_config.chain_id,
            tx_polling_interval: config.network.tx_polling_interval(),
            confirmations: config.network.confirmations(),
            max_block_range: config.max_block_range,
            block_range_reprobe_interval: config.block_range_reprobe_interval,
            indexer_start_block_number,
            max_requests_per_sec: config.max_rpc_requests_per_sec,
            expected_block_time_ms: expected_block_time_ms(&config),
        };

        config.chain_network = Some(chain_config.clone());
        let mut contracts = blokli_chain_types::ContractAddresses {
            token: network_config.addresses.token.to_hopr_address(),
            channels: network_config.addresses.channels.to_hopr_address(),
            announcements: network_config.addresses.announcements.to_hopr_address(),
            module_implementation: network_config.addresses.module_implementation.to_hopr_address(),
            node_safe_migration: network_config.addresses.node_safe_migration.to_hopr_address(),
            node_safe_registry: network_config.addresses.node_safe_registry.to_hopr_address(),
            ticket_price_oracle: network_config.addresses.ticket_price_oracle.to_hopr_address(),
            winning_probability_oracle: network_config.addresses.winning_probability_oracle.to_hopr_address(),
            node_stake_factory: network_config.addresses.node_stake_factory.to_hopr_address(),
            xhopr_token: network_config.addresses.xhopr_token.to_hopr_address(),
            curvy_aggregator: Default::default(),
            curvy_vault: Default::default(),
            curvy_portal_factory: Default::default(),
            curvy_shield_router: Default::default(),
            service_registry: network_config.addresses.service_registry.to_hopr_address(),
        };

        if let Some(override_contracts) = config.contracts_override {
            contracts = override_contracts;
        }

        if let Some(curvy_aggregator) = config.curvy_aggregator {
            if curvy_aggregator == Address::default() {
                return Err(ConfigError::Parse("curvy_aggregator must not be the zero address".to_string()).into());
            }
            contracts.curvy_aggregator = curvy_aggregator;
        }

        let mut additional_node_stake_factories = additional_stake_factory_deployments
            .into_iter()
            .map(|deployment| deployment.address)
            .filter(|address| *address != contracts.node_stake_factory)
            .collect::<Vec<_>>();
        additional_node_stake_factories.sort_unstable();
        additional_node_stake_factories.dedup();

        let non_factory_contracts = [
            contracts.token,
            contracts.channels,
            contracts.announcements,
            contracts.module_implementation,
            contracts.node_safe_migration,
            contracts.node_safe_registry,
            contracts.ticket_price_oracle,
            contracts.winning_probability_oracle,
            contracts.xhopr_token,
            contracts.curvy_aggregator,
            contracts.curvy_vault,
            contracts.curvy_portal_factory,
            contracts.service_registry,
        ];
        if let Some(conflicting_address) = additional_node_stake_factories
            .iter()
            .find(|address| non_factory_contracts.contains(address))
        {
            return Err(ConfigError::Parse(format!(
                "Historical StakeFactory address '{}' conflicts with another configured contract",
                conflicting_address
            ))
            .into());
        }
        config.indexer.resolved_additional_node_stake_factories = additional_node_stake_factories;

        config.contracts = contracts;

        tracing::info!(
            contract_addresses = ?config.contracts,
            additional_node_stake_factories = ?config.indexer.resolved_additional_node_stake_factories,
            "Resolved contract addresses",
        );

        config.validate().map_err(ConfigError::Validation)?;
        config.warn_on_block_time_override();
        Ok(config)
    }
}

/// Returns the expected block time of the chain in milliseconds, honouring `expected_block_time_ms`.
fn expected_block_time_ms(config: &Config) -> u64 {
    u64::try_from(config.expected_block_time().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    /// Serialises the tests that read or mutate the process environment.
    ///
    /// `load_config` layers environment variables over the config file, so a `temp_env` mutation
    /// in a concurrently running test would otherwise be observed here and change the result.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_guard() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    use std::{io::Write, os::unix::ffi::OsStringExt, time::Duration};

    use super::*;

    #[test]
    fn test_chain_expected_block_time_ms_uses_override() {
        let config: Config = toml::from_str("network = \"anvil-localhost\"\nexpected_block_time_ms = 2500")
            .expect("config should parse");
        assert_eq!(expected_block_time_ms(&config), 2500);
    }

    #[test]
    fn test_chain_expected_block_time_ms_defaults_to_network() {
        let config: Config = toml::from_str("network = \"anvil-localhost\"").expect("config should parse");
        assert_eq!(expected_block_time_ms(&config), 1000);
    }

    #[test]
    fn test_verbosity_from_arg_saturates_on_overlong_flag() {
        let arg = OsString::from(format!("-{}", "v".repeat(300)));

        assert_eq!(verbosity_from_arg(&arg), u8::MAX);
    }

    #[test]
    fn test_peek_verbosity_counts_short_verbose_flags() {
        let verbosity = peek_verbosity_from_args(vec![
            OsString::from("bloklid"),
            OsString::from("-v"),
            OsString::from("-vv"),
            OsString::from("-vvv"),
        ]);

        assert_eq!(verbosity, 6);
    }

    #[test]
    fn test_peek_verbosity_counts_long_verbose_flags() {
        let verbosity = peek_verbosity_from_args(vec![
            OsString::from("bloklid"),
            OsString::from("--verbose"),
            OsString::from("--verbose"),
        ]);

        assert_eq!(verbosity, 2);
    }

    #[test]
    fn test_peek_verbosity_ignores_non_verbose_flags() {
        let verbosity = peek_verbosity_from_args(vec![
            OsString::from("bloklid"),
            OsString::from("--version"),
            OsString::from("--verbose=debug"),
            OsString::from("-x"),
        ]);

        assert_eq!(verbosity, 0);
    }

    #[test]
    fn test_peek_verbosity_accumulates_only_verbose_args() {
        let verbosity = peek_verbosity_from_args(vec![
            OsString::from("bloklid"),
            OsString::from("--config"),
            OsString::from("blokli.toml"),
            OsString::from("-vv"),
            OsString::from("--verbose"),
        ]);

        assert_eq!(verbosity, 3);
    }

    #[cfg(unix)]
    #[test]
    fn test_peek_verbosity_ignores_non_utf8_args() {
        let verbosity = peek_verbosity_from_args(vec![
            OsString::from("bloklid"),
            OsString::from_vec(vec![0xFF, b'v']),
            OsString::from("-v"),
        ]);

        assert_eq!(verbosity, 1);
    }

    #[test]
    fn test_env_var_override() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars([("BLOKLI_DATABASE_URL", Some("postgres://env:5432/db"))], || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::PostgreSql(c)) => {
                    assert_eq!(c.url.as_deref(), Some("postgres://env:5432/db"));
                }
                _ => panic!("Expected PostgreSQL database config"),
            }
        });
    }

    #[test]
    fn test_env_var_override_safe_tx_prefetch() {
        // These two mappings target a nested section, so a typo in the dotted key would leave the
        // override silently inert. Assert both actually reach the config.
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [indexer.safe_tx_prefetch]
            batch_size = 16
            concurrency = 8
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_INDEXER_SAFE_TX_PREFETCH_BATCH_SIZE", Some("64")),
                ("BLOKLI_INDEXER_SAFE_TX_PREFETCH_CONCURRENCY", Some("2")),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let config = args.load_config(false).expect("Failed to load config");

                assert_eq!(config.indexer.safe_tx_prefetch.batch_size, 64);
                assert_eq!(config.indexer.safe_tx_prefetch.concurrency, 2);
            },
        );
    }

    #[test]
    fn test_curvy_aggregator_is_resolved_without_full_contract_override() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            curvy_aggregator = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let args = Args {
            verbose: 0,
            config: Some(file.path().to_path_buf()),
            command: None,
        };

        let config = args.load_config(false).expect("Curvy aggregator should resolve");

        assert!(config.contracts_override.is_none());
        assert_eq!(config.contracts.curvy_aggregator, Address::from([0xbb; 20]));
    }

    #[test]
    fn test_unsupported_historical_contracts_release_is_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            additional_node_stake_factory_releases = ["v1.2.3"]
        "#
        )
        .unwrap();
        let args = Args {
            verbose: 0,
            config: Some(file.path().to_path_buf()),
            command: None,
        };

        let error = args.load_config(false).expect_err("unsupported release should fail");

        assert!(error.to_string().contains("v1.2.3"));
        assert!(error.to_string().contains("not supported"));
    }

    #[test]
    fn test_logs_snapshot_with_additional_releases_is_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            enable_logs_snapshot = true
            logs_snapshot_url = "https://example.com/s.tar.xz"
            additional_node_stake_factory_releases = ["v1.2.3"]
        "#
        )
        .unwrap();
        let args = Args {
            verbose: 0,
            config: Some(file.path().to_path_buf()),
            command: None,
        };

        let error = args.load_config(false).expect_err("snapshot combination should fail");

        assert!(error.to_string().contains("enable_logs_snapshot"));
    }

    #[test]
    fn test_explicit_zero_curvy_aggregator_is_rejected() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            curvy_aggregator = "0x0000000000000000000000000000000000000000"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let args = Args {
            verbose: 0,
            config: Some(file.path().to_path_buf()),
            command: None,
        };

        let result = args.load_config(false);

        assert!(
            matches!(result, Err(BloklidError::Config(ConfigError::Parse(message))) if message.contains("zero address"))
        );
    }

    #[test]
    fn test_confirmation_settings_env_overrides() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let args = Args {
            verbose: 0,
            config: Some(file.path().to_path_buf()),
            command: None,
        };

        temp_env::with_vars(
            [
                ("BLOKLI_INDEXER_CONFIRMATION_DEPTH", Some("5")),
                ("BLOKLI_INDEXER_CONFIRMATION_MAX_SAFE_GAP", Some("20")),
            ],
            || {
                let config = args.load_config(false).expect("whole number settings should load");

                assert_eq!(config.indexer.confirmation.depth, Some(5));
                assert_eq!(
                    config.chain_network.unwrap().confirmations,
                    config.network.confirmations()
                );
                assert_eq!(config.indexer.confirmation.max_safe_gap, 20);
            },
        );

        let config = args.load_config(false).expect("omitted settings should load");
        assert_eq!(config.indexer.confirmation.depth, None);
        assert_eq!(config.indexer.confirmation.max_safe_gap, 32);
    }

    #[test]
    fn test_canonical_env_var_override() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("DATABASE_URL", Some("postgres://canonical:5432/db"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::PostgreSql(c)) => {
                    assert_eq!(c.url.as_deref(), Some("postgres://canonical:5432/db"));
                }
                _ => panic!("Expected PostgreSQL database config"),
            }
        });
    }

    #[test]
    fn test_env_only_database_config() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_DATABASE_TYPE", Some("postgresql")),
                ("BLOKLI_DATABASE_URL", Some("postgresql://user:pass@localhost/db")),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let config = args
                    .load_config(false)
                    .expect("Should load database config from environment");

                match config.database {
                    Some(crate::config::DatabaseConfig::PostgreSql(c)) => {
                        assert_eq!(c.url.as_deref(), Some("postgresql://user:pass@localhost/db"));
                        assert_eq!(c.max_connections, 10);
                    }
                    _ => panic!("Expected PostgreSQL database config"),
                }
            },
        );
    }

    #[test]
    fn test_missing_database_config_fails() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_DATABASE_TYPE", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let result = args.load_config(false);
            assert!(result.is_err(), "Should fail when database config is missing");

            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("database configuration"),
                "Error message should mention database configuration"
            );
        });
    }

    #[test]
    fn test_env_var_string_values_are_parsed_by_config_rs() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_NETWORK", Some("jura-dev"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.network,
                Network::JuraDev,
                "String env var should override config"
            );
        });
    }

    #[test]
    fn test_database_config_defaults_max_connections_to_10() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_DATABASE_MAX_CONNECTIONS", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::PostgreSql(c)) => {
                    assert_eq!(c.max_connections, 10, "PostgreSQL max_connections should default to 10");
                }
                _ => panic!("Expected PostgreSQL database config"),
            }
        });
    }

    #[test]
    fn test_database_config_max_connections_from_config_file() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            max_connections = 50
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_DATABASE_MAX_CONNECTIONS", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::PostgreSql(c)) => {
                    assert_eq!(
                        c.max_connections, 50,
                        "max_connections should be parsed as u32 from config file"
                    );
                }
                _ => panic!("Expected PostgreSQL database config"),
            }
        });
    }

    #[test]
    fn test_sqlite_database_config_max_connections_defaults() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "sqlite"
            index_path = "data/index.db"
            logs_path = "data/logs.db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_DATABASE_MAX_CONNECTIONS", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::Sqlite(c)) => {
                    assert_eq!(c.max_connections, 10, "SQLite max_connections should default to 10");
                }
                _ => panic!("Expected SQLite database config"),
            }
        });
    }

    #[test]
    fn test_env_var_blokli_database_max_connections_integer_casting() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_DATABASE_MAX_CONNECTIONS", Some("75"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::PostgreSql(c)) => {
                    assert_eq!(
                        c.max_connections, 75,
                        "BLOKLI_DATABASE_MAX_CONNECTIONS should be parsed as u32 from env var"
                    );
                }
                _ => panic!("Expected PostgreSQL database config"),
            }
        });
    }

    #[test]
    fn test_env_var_blokli_database_max_connections_for_sqlite() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "sqlite"
            index_path = "data/index.db"
            logs_path = "data/logs.db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_DATABASE_MAX_CONNECTIONS", Some("40"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");

            match config.database {
                Some(crate::config::DatabaseConfig::Sqlite(c)) => {
                    assert_eq!(
                        c.max_connections, 40,
                        "BLOKLI_DATABASE_MAX_CONNECTIONS should be parsed as u32 from env var for SQLite"
                    );
                }
                _ => panic!("Expected SQLite database config"),
            }
        });
    }

    #[test]
    fn test_boolean_env_var_with_true_string() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            fast_sync = false
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_INDEXER_FAST_SYNC", Some("true"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert!(
                config.indexer.fast_sync,
                "BLOKLI_INDEXER_FAST_SYNC should be parsed as bool"
            );
        });
    }

    #[test]
    fn test_boolean_env_var_with_digit_one() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            fast_sync = false
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_INDEXER_FAST_SYNC", Some("1"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert!(
                config.indexer.fast_sync,
                "BLOKLI_INDEXER_FAST_SYNC='1' should be parsed as boolean true"
            );
        });
    }

    #[test]
    fn test_boolean_env_var_with_digit_zero() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            fast_sync = true
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_INDEXER_FAST_SYNC", Some("0"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert!(
                !config.indexer.fast_sync,
                "BLOKLI_INDEXER_FAST_SYNC='0' should be parsed as boolean false"
            );
        });
    }

    #[test]
    fn test_boolean_env_var_false_string() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            fast_sync = true
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_INDEXER_FAST_SYNC", Some("false"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert!(
                !config.indexer.fast_sync,
                "BLOKLI_INDEXER_FAST_SYNC should be parsed as bool"
            );
        });
    }

    #[test]
    fn test_numeric_env_var_still_parsed_as_integer() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api.health]
            max_indexer_lag = 5
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_API_HEALTH_MAX_INDEXER_LAG", Some("20"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.api.health.max_indexer_lag, 20,
                "Non-boolean numeric config should parse as u64"
            );
        });
    }

    #[test]
    fn test_float_env_var_parsed_as_f64() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            gas_multiplier = 1.0
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_API_GAS_MULTIPLIER", Some("1.5"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.api.gas_multiplier, 1.5,
                "BLOKLI_API_GAS_MULTIPLIER should be parsed as f64"
            );
        });
    }

    #[test]
    fn test_invalid_gas_multiplier_rejected() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            gas_multiplier = 0.5
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_API_GAS_MULTIPLIER", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };
            let error = args
                .load_config(false)
                .expect_err("gas multiplier 0.0 should be invalid");
            assert!(
                error
                    .to_string()
                    .contains("api.gas_multiplier must be a finite number greater than or equal to 1"),
                "unexpected error: {error}"
            );
        });
    }

    #[test]
    fn test_max_fee_floor_below_priority_fee_floor_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            min_priority_fee_per_gas = 2000
            min_max_fee_per_gas = 1000
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_API_MIN_PRIORITY_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MIN_MAX_FEE_PER_GAS", None::<&str>),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };
                let error = args
                    .load_config(false)
                    .expect_err("a max fee floor below the priority fee floor should be invalid");
                assert!(
                    error.to_string().contains(
                        "api.min_max_fee_per_gas must be greater than or equal to api.min_priority_fee_per_gas"
                    ),
                    "unexpected error: {error}"
                );
            },
        );
    }

    #[test]
    fn test_max_priority_fee_below_min_priority_fee_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            min_priority_fee_per_gas = 2000
            max_priority_fee_per_gas = 1000
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_API_MIN_PRIORITY_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MAX_PRIORITY_FEE_PER_GAS", None::<&str>),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };
                let error = args
                    .load_config(false)
                    .expect_err("a max priority fee below the min priority fee should be invalid");
                assert!(
                    error.to_string().contains(
                        "api.max_priority_fee_per_gas must be greater than or equal to api.min_priority_fee_per_gas"
                    ),
                    "unexpected error: {error}"
                );
            },
        );
    }

    #[test]
    fn test_max_max_fee_below_min_max_fee_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            min_max_fee_per_gas = 2000
            max_max_fee_per_gas = 1000
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_API_MIN_PRIORITY_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MIN_MAX_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MAX_MAX_FEE_PER_GAS", None::<&str>),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };
                let error = args
                    .load_config(false)
                    .expect_err("a max fee ceiling below the max fee floor should be invalid");
                assert!(
                    error
                        .to_string()
                        .contains("api.max_max_fee_per_gas must be greater than or equal to api.min_max_fee_per_gas"),
                    "unexpected error: {error}"
                );
            },
        );
    }

    #[test]
    fn test_max_max_fee_below_max_priority_fee_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            min_priority_fee_per_gas = 10
            min_max_fee_per_gas = 100
            max_priority_fee_per_gas = 2000
            max_max_fee_per_gas = 1000
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_API_MIN_PRIORITY_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MAX_MAX_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MAX_PRIORITY_FEE_PER_GAS", None::<&str>),
                ("BLOKLI_API_MIN_MAX_FEE_PER_GAS", None::<&str>),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };
                let error = args
                    .load_config(false)
                    .expect_err("a max fee ceiling below the tip cap should be invalid");
                assert!(
                    error.to_string().contains(
                        "api.max_max_fee_per_gas must be greater than or equal to api.max_priority_fee_per_gas"
                    ),
                    "unexpected error: {error}"
                );
            },
        );
    }

    #[test]
    fn test_base_fee_headroom_factor_below_one_rejected() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api]
            base_fee_headroom_factor = 0.5
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars([("BLOKLI_API_BASE_FEE_HEADROOM_FACTOR", None::<&str>)], || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };
            let error = args
                .load_config(false)
                .expect_err("a headroom factor below 1 should be invalid");
            assert!(
                error
                    .to_string()
                    .contains("api.base_fee_headroom_factor must be a finite number greater than or equal to 1"),
                "unexpected error: {error}"
            );
        });
    }

    #[test]
    fn test_max_block_range_default() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_MAX_BLOCK_RANGE", None::<&str>),
                ("BLOKLI_BLOCK_RANGE_REPROBE_INTERVAL", None::<&str>),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let config = args.load_config(false).expect("Failed to load config");
                assert_eq!(config.max_block_range, 10000, "max_block_range should default to 10000");
                assert_eq!(config.block_range_reprobe_interval, 100);
            },
        );
    }

    #[test]
    fn test_max_block_range_from_config_file() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            max_block_range = 5000
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_MAX_BLOCK_RANGE", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.max_block_range, 5000,
                "max_block_range should be parsed from config file"
            );
        });
    }

    #[test]
    fn test_expected_block_time_ms_env_override() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "anvil-localhost"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_EXPECTED_BLOCK_TIME_MS", Some("2500"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(config.expected_block_time_ms, Some(2500));
        });
    }

    #[test]
    fn test_max_block_range_env_override() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            max_block_range = 5000
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_MAX_BLOCK_RANGE", Some("2500"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.max_block_range, 2500,
                "BLOKLI_MAX_BLOCK_RANGE env var should override config file"
            );
        });
    }

    #[test]
    fn test_block_range_reprobe_interval_from_config_file_and_env() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            block_range_reprobe_interval = 25
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();
        let args = Args {
            verbose: 0,
            config: Some(path),
            command: None,
        };

        temp_env::with_var("BLOKLI_BLOCK_RANGE_REPROBE_INTERVAL", None::<&str>, || {
            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(config.block_range_reprobe_interval, 25);
        });

        temp_env::with_var("BLOKLI_BLOCK_RANGE_REPROBE_INTERVAL", Some("0"), || {
            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(config.block_range_reprobe_interval, 0);
        });
    }

    #[test]
    fn test_max_block_range_zero_enables_auto_mode() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            max_block_range = 0
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_MAX_BLOCK_RANGE", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(config.max_block_range, 0, "max_block_range=0 should be accepted");
        });
    }

    #[test]
    fn test_max_rpc_requests_per_sec_zero_from_config() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            max_rpc_requests_per_sec = 0
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_MAX_RPC_REQUESTS_PER_SEC", None::<&str>, || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.max_rpc_requests_per_sec,
                Some(0),
                "max_rpc_requests_per_sec should preserve explicit 0 from config"
            );
        });
    }

    #[test]
    fn test_max_rpc_requests_per_sec_env_override_zero() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            max_rpc_requests_per_sec = 250
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_var("BLOKLI_MAX_RPC_REQUESTS_PER_SEC", Some("0"), || {
            let args = Args {
                verbose: 0,
                config: Some(path),
                command: None,
            };

            let config = args.load_config(false).expect("Failed to load config");
            assert_eq!(
                config.max_rpc_requests_per_sec,
                Some(0),
                "BLOKLI_MAX_RPC_REQUESTS_PER_SEC should override config file value"
            );
        });
    }

    #[test]
    fn test_telemetry_env_overrides() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_OTLP_ENDPOINT", Some("http://localhost:4317")),
                ("BLOKLI_OTLP_SIGNALS", Some("metrics,traces,logs")),
                ("BLOKLI_METRIC_EXPORT_INTERVAL", Some("15s")),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let config = args.load_config(false).expect("Failed to load config");
                assert_eq!(config.telemetry.otlp_endpoint.as_deref(), Some("http://localhost:4317"));
                assert_eq!(config.telemetry.otlp_signals, "metrics,traces,logs");
                assert_eq!(config.telemetry.metric_export_interval, Duration::from_secs(15));
            },
        );
    }

    #[test]
    fn test_blokli_config_path_env_var_used_when_no_config_flag() {
        let _env = env_guard();
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://from-env-path:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();
        let path_str = path.to_string_lossy().into_owned();

        temp_env::with_var("BLOKLI_CONFIG_PATH", Some(path_str.as_str()), || {
            let args = Args {
                verbose: 0,
                config: None,
                command: None,
            };

            // Without BLOKLI_CONFIG_PATH, use_default=false would return NoConfiguration.
            // With it set, the file must be loaded.
            let config = args
                .load_config(false)
                .expect("BLOKLI_CONFIG_PATH should provide the config file");
            assert_eq!(config.rpc_url, "http://from-env-path:8545");
        });
    }

    #[test]
    fn test_blokli_config_path_takes_precedence_over_config_flag() {
        let _env = env_guard();
        let mut flag_file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            flag_file,
            r#"
            network = "jura-dev"
            rpc_url = "http://from-flag:8545"
            [database]
            type = "postgresql"
            url = "postgres://flag:5432/db"
        "#
        )
        .unwrap();
        let flag_path = flag_file.path().to_path_buf();

        let mut env_file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            env_file,
            r#"
            network = "jura-dev"
            rpc_url = "http://from-env-path:8545"
            [database]
            type = "postgresql"
            url = "postgres://env:5432/db"
        "#
        )
        .unwrap();
        let env_path = env_file.path().to_path_buf();
        let env_path_str = env_path.to_string_lossy().into_owned();

        temp_env::with_var("BLOKLI_CONFIG_PATH", Some(env_path_str.as_str()), || {
            let args = Args {
                verbose: 0,
                config: Some(flag_path),
                command: None,
            };

            let config = args
                .load_config(false)
                .expect("Should load config from BLOKLI_CONFIG_PATH");
            assert_eq!(
                config.rpc_url, "http://from-env-path:8545",
                "BLOKLI_CONFIG_PATH must win over -c flag"
            );
        });
    }

    #[test]
    fn test_blokli_config_path_empty_string_is_treated_as_unset() {
        let _env = env_guard();
        temp_env::with_var("BLOKLI_CONFIG_PATH", Some(""), || {
            let args = Args {
                verbose: 0,
                config: None,
                command: None,
            };

            // An empty BLOKLI_CONFIG_PATH must be treated as unset.
            // use_default=false means the /etc/bloklid/bloklid.toml fallback is never consulted,
            // so with no -c flag and no valid BLOKLI_CONFIG_PATH this must always be NoConfiguration.
            let result = args.load_config(false);
            assert!(
                matches!(result, Err(BloklidError::Config(ConfigError::NoConfiguration))),
                "Expected NoConfiguration error, got: {result:?}"
            );
        });
    }

    #[test]
    fn test_transaction_limits_and_tracing_are_configurable() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [api.transactions]
            max_submitted_transactions = 200
            max_submitted_transactions_per_identity = 20
            terminal_transaction_ttl = "12h"
            max_terminal_transactions = 2000
            max_queued_trace_jobs = 40
            max_concurrent_trace_jobs = 3
            enable_revert_reason_tracing = false
        "#
        )
        .unwrap();
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                ("BLOKLI_API_TRANSACTIONS_MAX_SUBMITTED_TRANSACTIONS", Some("300")),
                (
                    "BLOKLI_API_TRANSACTIONS_MAX_SUBMITTED_TRANSACTIONS_PER_IDENTITY",
                    Some("30"),
                ),
                ("BLOKLI_API_TRANSACTIONS_TERMINAL_TRANSACTION_TTL", Some("24h")),
                ("BLOKLI_API_TRANSACTIONS_MAX_TERMINAL_TRANSACTIONS", Some("3000")),
                ("BLOKLI_API_TRANSACTIONS_MAX_QUEUED_TRACE_JOBS", Some("50")),
                ("BLOKLI_API_TRANSACTIONS_MAX_CONCURRENT_TRACE_JOBS", Some("4")),
                ("BLOKLI_API_TRANSACTIONS_ENABLE_REVERT_REASON_TRACING", Some("true")),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let config = args
                    .load_config(false)
                    .expect("Failed to load transaction configuration");
                assert_eq!(config.api.transactions.max_submitted_transactions, 300);
                assert_eq!(config.api.transactions.max_submitted_transactions_per_identity, 30);
                assert_eq!(
                    config.api.transactions.terminal_transaction_ttl,
                    Duration::from_secs(24 * 60 * 60)
                );
                assert_eq!(config.api.transactions.max_terminal_transactions, 3000);
                assert_eq!(config.api.transactions.max_queued_trace_jobs, 50);
                assert_eq!(config.api.transactions.max_concurrent_trace_jobs, 4);
                assert!(config.api.transactions.enable_revert_reason_tracing);
            },
        );
    }

    fn snapshot_config_file(indexer: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        writeln!(
            file,
            r#"
            network = "jura-dev"
            rpc_url = "http://localhost:8545"
            [database]
            type = "postgresql"
            url = "postgres://file:5432/db"
            [indexer]
            {indexer}
        "#
        )
        .unwrap();
        file
    }

    fn assert_snapshot_sha256_rejected(file: &tempfile::NamedTempFile) {
        let path = file.path().to_path_buf();
        temp_env::with_vars(
            [
                ("BLOKLI_INDEXER_ENABLE_LOGS_SNAPSHOT", None::<&str>),
                ("BLOKLI_INDEXER_LOGS_SNAPSHOT_URL", None),
                ("BLOKLI_INDEXER_LOGS_SNAPSHOT_SHA256", None),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let result = args.load_config(false);
                assert!(
                    matches!(
                        &result,
                        Err(BloklidError::Config(ConfigError::Validation(errors)))
                            if errors.to_string().contains("indexer.logs_snapshot_sha256")
                    ),
                    "expected a logs_snapshot_sha256 error, got {result:?}"
                );
            },
        );
    }

    #[test]
    fn test_enabled_logs_snapshot_without_sha256_is_rejected() {
        let file = snapshot_config_file(
            r#"enable_logs_snapshot = true
            logs_snapshot_url = "https://example.com/logs-snapshot.tar.xz""#,
        );
        assert_snapshot_sha256_rejected(&file);
    }

    #[test]
    fn test_logs_snapshot_url_without_sha256_is_rejected() {
        let file = snapshot_config_file(r#"logs_snapshot_url = "https://example.com/logs-snapshot.tar.xz""#);
        assert_snapshot_sha256_rejected(&file);
    }

    #[test]
    fn test_malformed_logs_snapshot_sha256_is_rejected() {
        let file = snapshot_config_file(
            r#"logs_snapshot_url = "https://example.com/logs-snapshot.tar.xz"
            logs_snapshot_sha256 = "abc""#,
        );
        assert_snapshot_sha256_rejected(&file);
    }

    #[test]
    fn test_all_digit_logs_snapshot_sha256_env_override_stays_a_string() {
        let digest = "0123456789".repeat(6) + "0123";
        let file = snapshot_config_file("enable_logs_snapshot = true");
        let path = file.path().to_path_buf();

        temp_env::with_vars(
            [
                (
                    "BLOKLI_INDEXER_LOGS_SNAPSHOT_URL",
                    Some("https://example.com/logs-snapshot.tar.xz"),
                ),
                ("BLOKLI_INDEXER_LOGS_SNAPSHOT_SHA256", Some(digest.as_str())),
            ],
            || {
                let args = Args {
                    verbose: 0,
                    config: Some(path),
                    command: None,
                };

                let config = args.load_config(false).expect("all-digit digest should load");
                assert_eq!(config.indexer.logs_snapshot_sha256.as_deref(), Some(digest.as_str()));
            },
        );
    }
}
