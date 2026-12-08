//! blokli-api - GraphQL API server for HOPR blokli indexer
//!
//! This crate provides a GraphQL API server built with Axum and async-graphql,
//! supporting HTTP/2 and Server-Sent Events (SSE) for subscriptions.

pub mod cache;
pub mod config;
pub mod conversions;
pub mod curvy;
pub mod errors;
pub mod loader;
pub mod logging;
pub mod metrics;
pub mod mutation;
pub mod query;
pub mod readiness;
pub mod schema;
pub mod server;
pub mod snapshot;
mod sse_connection;
pub mod subscription;
pub mod tls;
pub mod validation;

use std::{sync::Arc, time::Duration};

use axum::serve;
use blokli_chain_api::{
    rpc_adapter::RpcAdapter,
    transaction_executor::{RawTransactionExecutor, RawTransactionExecutorConfig},
    transaction_policy::TransactionPolicy,
    transaction_store::TransactionStore,
};
use blokli_chain_rpc::{
    client::{DefaultRetryPolicy, MetricsLayer},
    rate_limit::{RateLimitLayer, resolve_max_requests_per_sec},
    rpc::{RpcOperations, RpcOperationsConfig},
    transport::ReqwestClient,
};
use blokli_db::{
    db::{BlokliDbConfig, build_connect_options},
    utils::redact_database_url,
};
use config::ApiConfig;
use errors::{ApiError, ApiResult};
use hopr_bindings::exports::alloy::{
    rpc::client::ClientBuilder,
    transports::{http::ReqwestTransport, layers::RetryBackoffLayer},
};
use sea_orm::Database;
use tokio::net::TcpListener;
use tracing::{info, warn};

/// Longest a database read may hold the indexer's watermark lock.
///
/// The indexer cannot process a block while the lock is held, so a read that has to wait for a
/// free connection must fail rather than keep indexing waiting.
pub(crate) const SYNCHRONIZED_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Redact credentials from a database URL for safe logging
///
/// Converts URLs like `postgres://user:pass@host/db` to `postgres://***:***@host/db`
fn redact_url(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let scheme = &url[..scheme_end + 3];
        let rest = &url[scheme_end + 3..];

        // Check if there's an @ sign indicating credentials
        if let Some(at_pos) = rest.find('@') {
            let credentials = &rest[..at_pos];
            let after_at = &rest[at_pos..];

            // Redact the credentials part
            if credentials.contains(':') {
                format!("{}***:***{}", scheme, after_at)
            } else {
                format!("{}***{}", scheme, after_at)
            }
        } else {
            // No credentials, return as-is
            url.to_string()
        }
    } else {
        // Not a URL format, return as-is
        url.to_string()
    }
}

/// Start the API server
pub async fn start_server(network: String, finality: u16, config: ApiConfig) -> ApiResult<()> {
    config.validate_fee_settings().map_err(ApiError::ConfigError)?;

    // Initialize tracing
    logging::setup_tracing_env_like("blokli_api=info,tower_http=debug")
        .map_err(|error| ApiError::ConfigError(format!("Failed to initialize tracing: {error}")))?;

    info!("Starting blokli API server on {}", config.bind_address);
    info!("Connecting to database: {}", redact_database_url(&config.database_url));

    // Connect to database. Standalone deployments must use the same pool size as bloklid,
    // otherwise every API process adds an implicitly-sized pool on top of the configured
    // connection budget.
    let db_config = BlokliDbConfig {
        max_connections: config.max_connections,
        ..BlokliDbConfig::default()
    };
    let db = Database::connect(build_connect_options(&config.database_url, &db_config)).await?;
    info!("Database connection established");

    // Create a default IndexerState for standalone API server
    // This is only used for subscription coordination, not for actual indexing
    // Use small buffer sizes since no events will flow through in standalone mode
    let indexer_state = blokli_chain_indexer::IndexerState::new(16, 16);

    // Create stub transaction components for standalone mode
    // These are required for the GraphQL schema but won't be used since mutations
    // are typically called through bloklid, not standalone API
    warn!("Running in standalone mode - transaction mutations will not work without bloklid");

    let transaction_store = Arc::new(TransactionStore::new());
    // Standalone mode is a development/ops path, not a production relay: the network allow-set is
    // enforced by bloklid, which builds it from the resolved contract addresses. Whitelisting here
    // would reject everything whenever `contract_addresses` is left at its (zero) default.
    let transaction_policy = Arc::new(TransactionPolicy::AllowAll);

    // Create RPC connection for balance queries
    info!("Connecting to RPC: {}", redact_url(&config.rpc_url));
    let rpc_url = url::Url::parse(&config.rpc_url).map_err(|e| {
        ApiError::ConfigError(format!(
            "Failed to parse RPC URL '{}': {}",
            redact_url(&config.rpc_url),
            e
        ))
    })?;
    let transport_client = ReqwestTransport::new(rpc_url);
    // Standalone mode has no rate setting: apply the default cap.
    let max_requests_per_sec = resolve_max_requests_per_sec(None);
    let rpc_client = ClientBuilder::default()
        .layer(RetryBackoffLayer::new_with_policy(
            2,
            100,
            max_requests_per_sec.map_or(u64::MAX, |rate| u64::from(rate.get())),
            DefaultRetryPolicy::default(),
        ))
        .layer(RateLimitLayer::new(max_requests_per_sec))
        .layer(MetricsLayer)
        .transport(transport_client.clone(), transport_client.guess_local());

    let rpc_operations = RpcOperations::new(
        rpc_client.clone(),
        ReqwestClient::new(),
        RpcOperationsConfig {
            chain_id: config.chain_id,
            contract_addrs: config.contract_addresses,
            ..Default::default()
        },
        None,
    )
    .map_err(|e| ApiError::ConfigError(format!("Failed to create RPC operations: {}", e)))?;

    let rpc_adapter = Arc::new(RpcAdapter::new(rpc_operations.clone()));

    let transaction_executor = Arc::new(RawTransactionExecutor::with_shared_dependencies(
        rpc_adapter,
        transaction_store.clone(),
        transaction_policy,
        RawTransactionExecutorConfig::default(),
    ));

    // Build the application
    let app = server::build_app(
        server::ApiDatabases::single(db),
        network,
        config.clone(),
        config.expected_block_time,
        finality,
        indexer_state,
        transaction_executor,
        transaction_store,
        Arc::new(rpc_operations),
    )
    .await?;

    // Create TCP listener
    let listener = TcpListener::bind(config.bind_address).await?;

    let protocol = if config.tls.is_some() { "https" } else { "http" };

    info!("GraphQL endpoint: {}://{}/graphql", protocol, config.bind_address);
    if config.playground_enabled {
        info!("GraphQL Playground: {}://{}/graphql", protocol, config.bind_address);
    }
    #[cfg(feature = "telemetry")]
    info!("Metrics endpoint: {}://{}/metrics", protocol, config.bind_address);
    #[cfg(not(feature = "telemetry"))]
    info!("Metrics endpoint disabled (build without telemetry feature)");
    info!("Health check: {}://{}/healthz", protocol, config.bind_address);
    info!("Readiness check: {}://{}/readyz", protocol, config.bind_address);

    // Start the server with TLS if configured
    if let Some(tls_config) = config.tls {
        info!("Starting server with TLS 1.3");
        let tls_acceptor = tls::create_tls_acceptor(&tls_config)?;
        let tls_listener = tls::TlsListener::new(tls_acceptor, listener);

        serve(tls_listener, app).await?;
    } else {
        info!("Starting server without TLS (HTTP only)");
        serve(listener, app).await?;
    }

    Ok(())
}
