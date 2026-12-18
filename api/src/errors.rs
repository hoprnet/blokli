//! Error types and utilities for the blokli API
//!
//! This module provides:
//! - Server-level errors (ApiError enum) for infrastructure failures
//! - GraphQL error codes and message templates for API responses
//! - Builder functions for creating GraphQL error types with consistent formatting

use std::time::Duration;

use async_graphql::ErrorExtensions;
use blokli_api_types::{
    ContractNotAllowedError, FunctionNotAllowedError, HoprActionRejectedError, HoprActionThrottledError,
    InvalidAddressError, InvalidTransactionIdError, MissingFilterError, OverloadedError, QueryFailedError, RpcError,
    TimeoutError,
};
use blokli_chain_api::broadcast_error::{BroadcastRejection, classify_broadcast_error};
use blokli_chain_indexer::state::SynchronizedReadError;
use thiserror::Error;

// ============================================================================
// Server-Level Errors
// ============================================================================

/// API-related errors for server infrastructure
#[derive(Debug, Error)]
pub enum ApiError {
    /// Server binding error
    #[error("Failed to bind server: {0}")]
    BindError(#[from] std::io::Error),

    /// Database error
    #[error("Database error: {0}")]
    DatabaseError(#[from] sea_orm::DbErr),

    /// Configuration error
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// Internal server error
    #[error("Internal server error: {0}")]
    InternalError(#[from] anyhow::Error),

    /// Generic box error
    #[error("Error: {0}")]
    BoxError(#[from] Box<dyn std::error::Error>),
}

/// Result type alias for API operations
pub type ApiResult<T> = Result<T, ApiError>;

// ============================================================================
// GraphQL Error Codes
// ============================================================================

/// Error codes for GraphQL API errors
///
/// All GraphQL error responses use these standardized codes for consistent
/// client-side error handling.
pub mod codes {
    /// Context retrieval errors (database connection, config, etc.)
    pub const CONTEXT_ERROR: &str = "CONTEXT_ERROR";

    /// Database query execution failures
    pub const QUERY_FAILED: &str = "QUERY_FAILED";

    /// Resource not found errors
    pub const NOT_FOUND: &str = "NOT_FOUND";

    /// Invalid address format errors
    pub const INVALID_ADDRESS: &str = "INVALID_ADDRESS";

    /// Invalid service type identifier
    pub const INVALID_SERVICE_TYPE: &str = "INVALID_SERVICE_TYPE";

    /// Type conversion errors (e.g., i64 to i32)
    pub const CONVERSION_ERROR: &str = "CONVERSION_ERROR";

    /// Numeric overflow errors
    pub const OVERFLOW: &str = "OVERFLOW";

    /// Feature not yet implemented
    pub const NOT_IMPLEMENTED: &str = "NOT_IMPLEMENTED";

    /// Transaction validation failures
    pub const VALIDATION_FAILED: &str = "VALIDATION_FAILED";

    /// Blockchain RPC operation errors
    pub const RPC_ERROR: &str = "RPC_ERROR";

    /// The RPC node already holds this exact transaction
    pub const ALREADY_KNOWN: &str = "ALREADY_KNOWN";

    /// The RPC node refused the transaction: another one with the same nonce is pending and
    /// this one does not pay enough more to replace it
    pub const REPLACEMENT_UNDERPRICED: &str = "REPLACEMENT_UNDERPRICED";

    /// The pending transaction of this signer and nonce was already replaced the configured
    /// maximum number of times (`api.transactions.max_replacements_per_nonce`)
    pub const REPLACEMENT_LIMIT_REACHED: &str = "REPLACEMENT_LIMIT_REACHED";

    /// The RPC node refused the transaction: its nonce was already used
    pub const NONCE_TOO_LOW: &str = "NONCE_TOO_LOW";

    /// The RPC node refused the transaction: its nonce is ahead of the signer's next nonce
    pub const NONCE_TOO_HIGH: &str = "NONCE_TOO_HIGH";

    /// The RPC node refused the transaction: its fees are below the base fee or the node's minimum
    pub const FEE_TOO_LOW: &str = "FEE_TOO_LOW";

    /// The RPC node refused the transaction: the signer cannot pay for its gas
    pub const INSUFFICIENT_FUNDS: &str = "INSUFFICIENT_FUNDS";

    /// Generic internal server errors
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";

    /// Contract not in allowlist
    pub const CONTRACT_NOT_ALLOWED: &str = "CONTRACT_NOT_ALLOWED";

    /// Function selector not allowed
    pub const FUNCTION_NOT_ALLOWED: &str = "FUNCTION_NOT_ALLOWED";

    /// Operation timeout
    pub const TIMEOUT: &str = "TIMEOUT";

    /// Transaction submission capacity is exhausted; the client should retry later
    pub const SUBMISSION_CAPACITY_EXCEEDED: &str = "SUBMISSION_CAPACITY_EXCEEDED";

    /// A supported HOPR action failed Blokli's deterministic preflight.
    pub const HOPR_ACTION_REJECTED: &str = "HOPR_ACTION_REJECTED";

    /// Repeated invalid HOPR submissions from one signer are temporarily suppressed.
    pub const HOPR_ACTION_THROTTLED: &str = "HOPR_ACTION_THROTTLED";

    /// Invalid transaction ID format
    pub const INVALID_TRANSACTION_ID: &str = "INVALID_TRANSACTION_ID";

    /// Missing required filter parameter
    pub const MISSING_FILTER: &str = "MISSING_FILTER";

    /// Malformed data in database
    pub const INVALID_DB_DATA: &str = "INVALID_DB_DATA";

    /// Invalid filter combination
    pub const INVALID_FILTER: &str = "INVALID_FILTER";

    /// Channel not found
    pub const CHANNEL_NOT_FOUND: &str = "CHANNEL_NOT_FOUND";

    /// Invalid pagination parameters
    pub const INVALID_PAGINATION: &str = "INVALID_PAGINATION";
    pub const INVALID_CONFIRMATIONS: &str = "INVALID_CONFIRMATIONS";

    /// Request exceeds an allowed resource limit
    pub const LIMIT_EXCEEDED: &str = "LIMIT_EXCEEDED";

    /// A subscription receiver fell behind its event source.
    pub const SUBSCRIPTION_LAGGED: &str = "SUBSCRIPTION_LAGGED";

    /// A resume cursor points past the position this server has indexed; the client should start from a snapshot
    pub const CURSOR_AHEAD_OF_INDEX: &str = "CURSOR_AHEAD_OF_INDEX";

    /// Requested schema version is not supported by this server
    pub const UNSUPPORTED_SCHEMA_VERSION: &str = "UNSUPPORTED_SCHEMA_VERSION";

    /// The X-Blokli-Schema-Version header value is not a valid non-negative integer
    pub const INVALID_SCHEMA_VERSION_HEADER: &str = "INVALID_SCHEMA_VERSION_HEADER";

    /// A requested optional feature is disabled in the server configuration
    pub const FEATURE_DISABLED: &str = "FEATURE_DISABLED";
}

// ============================================================================
// GraphQL Error Message Templates
// ============================================================================

/// Message templates for common error scenarios
///
/// These functions provide consistent error message formatting across the API.
pub mod messages {
    use std::time::Duration;

    /// Context retrieval error message
    pub fn context_error(context_type: &str, error: impl std::fmt::Display) -> String {
        format!("Failed to get {} from context: {}", context_type, error)
    }

    /// Database connection error message
    pub fn db_connection_error(error: impl std::fmt::Display) -> String {
        format!("Failed to get database connection: {}", error)
    }

    /// Database query error message
    pub fn query_error(operation: &str, error: impl std::fmt::Display) -> String {
        format!("Database query failed during {}: {}", operation, error)
    }

    /// Resource not found error message
    pub fn not_found(resource_type: &str, identifier: impl std::fmt::Display) -> String {
        format!("{} not found: {}", resource_type, identifier)
    }

    /// Address validation error messages
    pub fn empty_address() -> String {
        "Address cannot be empty".to_string()
    }

    pub fn invalid_address(address: &str, error: impl std::fmt::Display) -> String {
        format!("Invalid address '{}': {}", address, error)
    }

    pub fn invalid_address_length(actual_length: usize) -> String {
        format!(
            "Invalid address: must be 40 hex characters (20 bytes), got {} characters",
            actual_length
        )
    }

    pub fn invalid_address_characters() -> String {
        "Invalid address: contains non-hexadecimal characters".to_string()
    }

    /// Service type validation error message
    pub fn invalid_service_type(service_type: &str, error: impl std::fmt::Display) -> String {
        format!(
            "Invalid service type '{}': {}. Give an ASCII name such as gvpn:exit, or the 0x-prefixed 32-byte id",
            service_type, error
        )
    }

    /// Type conversion error message
    pub fn conversion_error(from_type: &str, to_type: &str, value: impl std::fmt::Display) -> String {
        format!(
            "Cannot convert {} to {}: value {} out of range",
            from_type, to_type, value
        )
    }

    /// Numeric overflow error message
    pub fn overflow_error(operation: &str, value: impl std::fmt::Display) -> String {
        format!("Numeric overflow in {}: {}", operation, value)
    }

    /// Not implemented feature message
    pub fn not_implemented(feature: &str) -> String {
        format!("{} is not yet implemented", feature)
    }

    /// Transaction validation error message
    pub fn validation_failed(reason: &str) -> String {
        format!("Transaction validation failed: {}", reason)
    }

    /// RPC error message
    pub fn rpc_error(operation: &str, error: impl std::fmt::Display) -> String {
        format!("RPC error during {}: {}", operation, error)
    }

    /// Internal error message
    pub fn internal_error(context: &str, error: impl std::fmt::Display) -> String {
        format!("Internal error in {}: {}", context, error)
    }

    /// Optional feature disabled error message
    pub fn feature_disabled(feature: &str) -> String {
        format!("{} is disabled in the server configuration", feature)
    }

    /// Missing filter error message
    pub fn missing_filter(filter_name: &str, context: &str) -> String {
        format!("Missing required filter '{}' for {}", filter_name, context)
    }

    /// Invalid database data error message
    pub fn invalid_db_data(field: &str, reason: &str) -> String {
        format!("Invalid data in database field '{}': {}", field, reason)
    }

    /// Invalid filter combination message
    pub fn invalid_filter(reason: &str) -> String {
        format!("Invalid filter combination: {}", reason)
    }

    /// Channel not found message
    pub fn channel_not_found(channel_id: impl std::fmt::Display) -> String {
        format!("Channel not found: {}", channel_id)
    }

    /// Invalid pagination parameters message
    pub fn invalid_pagination(reason: &str) -> String {
        format!("Invalid pagination parameters: {}", reason)
    }

    /// Invalid confirmations value message
    pub fn invalid_confirmations(value: impl std::fmt::Display, max: u64) -> String {
        format!(
            "Invalid confirmations value: {}. Must be between 0 and {} (default: 3)",
            value, max
        )
    }

    /// Subscription lag error message.
    pub fn subscription_lagged(stream: &str, missed: impl std::fmt::Display) -> String {
        format!("{stream} lagged and missed {missed} events; reconnect to resume from a persisted position")
    }

    /// Message for a resume cursor that is ahead of the indexed position
    pub fn cursor_ahead_of_index(
        cursor_block: impl std::fmt::Display,
        indexed_block: impl std::fmt::Display,
    ) -> String {
        format!(
            "Resume cursor at block {cursor_block} is ahead of the last indexed block {indexed_block}; subscribe \
             without a cursor to start from a snapshot"
        )
    }

    /// Resource limit exceeded message
    pub fn limit_exceeded(resource: &str, actual: impl std::fmt::Display, max: impl std::fmt::Display) -> String {
        format!(
            "{} limit exceeded: {} exceeds the maximum of {}; narrow the query with a filter",
            resource, actual, max
        )
    }

    /// Transaction submission capacity exhausted message
    pub fn submission_capacity_exceeded() -> String {
        "Transaction submission capacity is exhausted; retry later".to_string()
    }

    /// Ticket parameters missing or incomplete message
    pub fn ticket_params_incomplete() -> String {
        "Ticket parameters are not yet available".to_string()
    }

    /// Network status unavailable message
    pub fn network_status_unavailable() -> String {
        "Network status is not yet available".to_string()
    }

    /// Message for a read that held the indexer's watermark lock for too long
    pub fn synchronized_read_timed_out(operation: &str, timeout: Duration) -> String {
        format!("{operation} did not complete within {timeout:?} while synchronized with the indexer; retry later")
    }

    /// Message for a read that never started because the indexer held the watermark lock
    pub fn synchronized_read_lock_timed_out(operation: &str, timeout: Duration) -> String {
        format!("{operation} could not start within {timeout:?} because the indexer is busy; retry later")
    }

    /// Message for a subscription that waited too long for its turn to load a snapshot
    pub fn snapshot_queue_timed_out(timeout: Duration) -> String {
        format!(
            "Too many subscriptions are loading their initial state; none became free within {timeout:?}, retry later"
        )
    }
}

// ============================================================================
// GraphQL Error Builder Functions
// ============================================================================

/// Value accepted by the context-error builder.
pub trait ContextErrorMessage {
    fn context_error_message(self) -> String;
}

impl ContextErrorMessage for String {
    fn context_error_message(self) -> String {
        self
    }
}

impl ContextErrorMessage for async_graphql::Error {
    fn context_error_message(self) -> String {
        self.message
    }
}

/// Creates a QueryFailedError for context retrieval failures.
pub fn context_error(context_type: &str, error: impl ContextErrorMessage) -> QueryFailedError {
    QueryFailedError {
        code: codes::CONTEXT_ERROR.to_string(),
        message: messages::context_error(context_type, error.context_error_message()),
    }
}

/// Creates a QueryFailedError for database connection failures
pub fn db_connection_error(error: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::CONTEXT_ERROR.to_string(),
        message: messages::db_connection_error(error),
    }
}

/// Creates a QueryFailedError for database query failures
pub fn query_failed(operation: &str, error: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::QUERY_FAILED.to_string(),
        message: messages::query_error(operation, error),
    }
}

/// Creates a QueryFailedError for resource not found errors
pub fn not_found(resource_type: &str, identifier: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::NOT_FOUND.to_string(),
        message: messages::not_found(resource_type, identifier),
    }
}

/// Creates an InvalidAddressError for empty addresses
pub fn empty_address_error() -> InvalidAddressError {
    InvalidAddressError {
        code: codes::INVALID_ADDRESS.to_string(),
        message: messages::empty_address(),
        address: String::new(),
    }
}

/// Creates an InvalidAddressError for invalid address format
pub fn invalid_address_error(address: impl Into<String>, error: impl std::fmt::Display) -> InvalidAddressError {
    let address_str = address.into();
    InvalidAddressError {
        code: codes::INVALID_ADDRESS.to_string(),
        message: messages::invalid_address(&address_str, error),
        address: address_str,
    }
}

/// Creates an InvalidAddressError from a validation error message
///
/// Use this when you have a validation error message string directly
pub fn invalid_address_from_message(address: impl Into<String>, message: String) -> InvalidAddressError {
    InvalidAddressError {
        code: codes::INVALID_ADDRESS.to_string(),
        message,
        address: address.into(),
    }
}

/// Creates a QueryFailedError for invalid address validation
///
/// Use this when the result type expects QueryFailedError instead of InvalidAddressError
pub fn invalid_address_query_failed(message: String) -> QueryFailedError {
    QueryFailedError {
        code: codes::INVALID_ADDRESS.to_string(),
        message,
    }
}

/// Creates a QueryFailedError for a service type identifier that cannot be parsed
///
/// Use this when the result type expects QueryFailedError, which is the case for every service
/// registry query: the registry has no dedicated invalid-input member in its result unions.
pub fn invalid_service_type_query_failed(message: String) -> QueryFailedError {
    QueryFailedError {
        code: codes::INVALID_SERVICE_TYPE.to_string(),
        message,
    }
}

/// Creates a QueryFailedError for type conversion failures
pub fn conversion_error(from_type: &str, to_type: &str, value: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::CONVERSION_ERROR.to_string(),
        message: messages::conversion_error(from_type, to_type, value),
    }
}

/// Creates a QueryFailedError for numeric overflow
pub fn overflow_error(operation: &str, value: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::OVERFLOW.to_string(),
        message: messages::overflow_error(operation, value),
    }
}

/// Creates a QueryFailedError for an exceeded resource limit
pub fn limit_exceeded(resource: &str, actual: impl std::fmt::Display, max: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::LIMIT_EXCEEDED.to_string(),
        message: messages::limit_exceeded(resource, actual, max),
    }
}

/// Creates a QueryFailedError for not implemented features
pub fn not_implemented(feature: &str) -> QueryFailedError {
    QueryFailedError {
        code: codes::NOT_IMPLEMENTED.to_string(),
        message: messages::not_implemented(feature),
    }
}

/// Creates a QueryFailedError for transaction validation failures
pub fn validation_failed(reason: &str) -> QueryFailedError {
    QueryFailedError {
        code: codes::VALIDATION_FAILED.to_string(),
        message: messages::validation_failed(reason),
    }
}

/// Creates an RpcError for blockchain RPC operation failures
pub fn rpc_error(operation: &str, error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: codes::RPC_ERROR.to_string(),
        message: messages::rpc_error(operation, error),
    }
}

/// Creates a QueryFailedError for blockchain RPC operation failures
///
/// Use this variant when the result type expects QueryFailedError instead of RpcError
pub fn rpc_query_failed(operation: &str, error: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::RPC_ERROR.to_string(),
        message: messages::rpc_error(operation, error),
    }
}

/// Creates a QueryFailedError for internal server errors
pub fn internal_error(context: &str, error: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::INTERNAL_ERROR.to_string(),
        message: messages::internal_error(context, error),
    }
}

/// Creates a MissingFilterError for missing required filters
pub fn missing_filter_error(filter_name: &str, context: &str) -> MissingFilterError {
    MissingFilterError {
        code: codes::MISSING_FILTER.to_string(),
        message: messages::missing_filter(filter_name, context),
    }
}

/// Creates a QueryFailedError for invalid database data
pub fn invalid_db_data(field: &str, reason: &str) -> QueryFailedError {
    QueryFailedError {
        code: codes::INVALID_DB_DATA.to_string(),
        message: messages::invalid_db_data(field, reason),
    }
}

/// Creates a QueryFailedError for invalid filter combinations
pub fn invalid_filter(reason: &str) -> QueryFailedError {
    QueryFailedError {
        code: codes::INVALID_FILTER.to_string(),
        message: messages::invalid_filter(reason),
    }
}

/// Creates a QueryFailedError for channel not found
pub fn channel_not_found(channel_id: impl std::fmt::Display) -> QueryFailedError {
    QueryFailedError {
        code: codes::CHANNEL_NOT_FOUND.to_string(),
        message: messages::channel_not_found(channel_id),
    }
}

/// Creates a QueryFailedError for invalid pagination parameters
pub fn invalid_pagination(reason: &str) -> QueryFailedError {
    QueryFailedError {
        code: codes::INVALID_PAGINATION.to_string(),
        message: messages::invalid_pagination(reason),
    }
}

/// Creates an InvalidTransactionIdError for invalid transaction ID format
pub fn invalid_transaction_id(transaction_id: impl Into<String>) -> InvalidTransactionIdError {
    let tx_id = transaction_id.into();
    InvalidTransactionIdError {
        code: codes::INVALID_TRANSACTION_ID.to_string(),
        message: format!("Invalid transaction ID format: {}", tx_id),
        transaction_id: tx_id,
    }
}

/// Creates a QueryFailedError for incomplete ticket parameters
pub fn ticket_params_incomplete() -> QueryFailedError {
    QueryFailedError {
        code: codes::NOT_FOUND.to_string(),
        message: messages::ticket_params_incomplete(),
    }
}

/// Creates a QueryFailedError for unavailable network status
pub fn network_status_unavailable() -> QueryFailedError {
    QueryFailedError {
        code: codes::NOT_FOUND.to_string(),
        message: messages::network_status_unavailable(),
    }
}

/// Converts an async_graphql::Error to a QueryFailedError
///
/// This is useful when wrapping errors from async-graphql operations
pub fn from_graphql_error(error: async_graphql::Error) -> QueryFailedError {
    QueryFailedError {
        code: codes::INTERNAL_ERROR.to_string(),
        message: error.message,
    }
}

/// Creates a ContractNotAllowedError for contract allowlist validation failures
pub fn contract_not_allowed(contract_address: impl Into<String>) -> ContractNotAllowedError {
    let address = contract_address.into();
    ContractNotAllowedError {
        code: codes::CONTRACT_NOT_ALLOWED.to_string(),
        message: format!("Contract not allowed: {}", address),
        contract_address: address,
    }
}

/// Creates a FunctionNotAllowedError for function selector validation failures
pub fn function_not_allowed(
    contract_address: impl Into<String>,
    function_selector: impl Into<String>,
) -> FunctionNotAllowedError {
    let address = contract_address.into();
    let selector = function_selector.into();
    FunctionNotAllowedError {
        code: codes::FUNCTION_NOT_ALLOWED.to_string(),
        message: format!("Function not allowed: contract={}, selector={}", address, selector),
        contract_address: address,
        function_selector: selector,
    }
}

/// Creates a TimeoutError for operation timeout failures
pub fn timeout_error(message: impl Into<String>) -> TimeoutError {
    TimeoutError {
        code: codes::TIMEOUT.to_string(),
        message: message.into(),
    }
}

/// Creates a QueryFailedError for a read that held the indexer's watermark lock for too long
pub fn synchronized_read_timed_out(operation: &str, timeout: Duration) -> QueryFailedError {
    QueryFailedError {
        code: codes::TIMEOUT.to_string(),
        message: messages::synchronized_read_timed_out(operation, timeout),
    }
}

/// Creates a QueryFailedError for a read that never started because the indexer held the lock
pub fn synchronized_read_lock_timed_out(operation: &str, timeout: Duration) -> QueryFailedError {
    QueryFailedError {
        code: codes::TIMEOUT.to_string(),
        message: messages::synchronized_read_lock_timed_out(operation, timeout),
    }
}

/// Creates a QueryFailedError for a synchronized read that gave up, keeping the reason apart
pub fn synchronized_read_failed(operation: &str, error: SynchronizedReadError) -> QueryFailedError {
    match error {
        SynchronizedReadError::LockTimeout(timeout) => synchronized_read_lock_timed_out(operation, timeout),
        SynchronizedReadError::ReadTimeout(timeout) => synchronized_read_timed_out(operation, timeout),
    }
}

/// Creates a QueryFailedError for a subscription that waited too long to load its snapshot
pub fn snapshot_queue_timed_out(timeout: Duration) -> QueryFailedError {
    QueryFailedError {
        code: codes::TIMEOUT.to_string(),
        message: messages::snapshot_queue_timed_out(timeout),
    }
}

/// Creates an RpcError for validation failures
pub fn rpc_validation_failed(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: codes::VALIDATION_FAILED.to_string(),
        message: error.to_string(),
    }
}

/// Creates an RpcError for RPC operation failures with custom message
pub fn rpc_error_with_message(message: impl Into<String>) -> RpcError {
    RpcError {
        code: codes::RPC_ERROR.to_string(),
        message: message.into(),
    }
}

/// Creates an RpcError for a raw transaction the RPC node refused to accept
///
/// The code identifies the refusal reason when the node's message is recognised, and is
/// `RPC_ERROR` otherwise (transport failures, unrecognised messages).
pub fn rpc_broadcast_error(message: impl Into<String>) -> RpcError {
    let message = message.into();
    let code = match classify_broadcast_error(&message) {
        Some(BroadcastRejection::AlreadyKnown) => codes::ALREADY_KNOWN,
        Some(BroadcastRejection::ReplacementUnderpriced) => codes::REPLACEMENT_UNDERPRICED,
        Some(BroadcastRejection::NonceTooLow) => codes::NONCE_TOO_LOW,
        Some(BroadcastRejection::NonceTooHigh) => codes::NONCE_TOO_HIGH,
        Some(BroadcastRejection::FeeTooLow) => codes::FEE_TOO_LOW,
        Some(BroadcastRejection::InsufficientFunds) => codes::INSUFFICIENT_FUNDS,
        None => codes::RPC_ERROR,
    };
    RpcError {
        code: code.to_string(),
        message,
    }
}

/// Creates an RpcError for a replacement that pays less than the minimum fees.
///
/// `message` carries the minimum `maxFeePerGas` and `maxPriorityFeePerGas`. The code is the one
/// already used when the node refuses a replacement, so clients handle both alike.
pub fn replacement_underpriced(message: impl Into<String>) -> RpcError {
    RpcError {
        code: codes::REPLACEMENT_UNDERPRICED.to_string(),
        message: message.into(),
    }
}

/// Creates an RpcError for a nonce whose pending transaction was replaced the maximum number of times.
pub fn replacement_limit_reached(message: impl Into<String>) -> RpcError {
    RpcError {
        code: codes::REPLACEMENT_LIMIT_REACHED.to_string(),
        message: message.into(),
    }
}

/// Creates an Overloaded error for an exhausted transaction submission capacity
/// This is a transient, retryable condition rather than an internal failure, so
/// it carries its own code instead of `INTERNAL_ERROR`.
pub fn submission_capacity_exceeded() -> OverloadedError {
    OverloadedError {
        code: codes::SUBMISSION_CAPACITY_EXCEEDED.to_string(),
        message: messages::submission_capacity_exceeded(),
    }
}

/// Creates a HoprActionRejectedError for a deterministic HOPR preflight failure.
///
/// `operation` and `reason` are fixed-cardinality strings produced by the chain-api policy,
/// never client input, so they are safe to surface verbatim.
pub fn hopr_action_rejected(operation: &str, reason_code: &str, reason_message: &str) -> HoprActionRejectedError {
    HoprActionRejectedError {
        code: codes::HOPR_ACTION_REJECTED.to_string(),
        message: format!("HOPR {operation} rejected before broadcast: {reason_message}"),
        operation: operation.to_string(),
        reason: reason_code.to_string(),
    }
}

/// Creates a HoprActionThrottledError for a signer on invalid-action cooldown.
pub fn hopr_action_throttled(
    operation: &str,
    reason_code: &str,
    reason_message: &str,
    retry_after: std::time::Duration,
) -> HoprActionThrottledError {
    // Rounded up, not truncated: a sub-second cooldown reported as `0` would invite an
    // immediate retry that is refused again. Saturating at i32::MAX, since a cooldown that
    // long is not representable in GraphQL and is not a configuration we support.
    let whole_seconds = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    let retry_after_seconds = i32::try_from(whole_seconds).unwrap_or(i32::MAX);
    HoprActionThrottledError {
        code: codes::HOPR_ACTION_THROTTLED.to_string(),
        message: format!(
            "HOPR {operation} is temporarily suppressed after repeated invalid submissions ({reason_message}); retry \
             in {retry_after_seconds}s"
        ),
        operation: operation.to_string(),
        reason: reason_code.to_string(),
        retry_after_seconds,
    }
}

/// Creates an RpcError for internal errors
pub fn rpc_internal_error(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: codes::INTERNAL_ERROR.to_string(),
        message: error.to_string(),
    }
}

/// Creates an async_graphql::Error for unsupported schema version requests
pub fn unsupported_schema_version(version: u32) -> async_graphql::Error {
    async_graphql::Error::new(format!("Unsupported schema version: {}", version))
        .extend_with(|_, e| e.set("code", codes::UNSUPPORTED_SCHEMA_VERSION))
}

/// Creates an async_graphql::Error for a malformed X-Blokli-Schema-Version header
pub fn invalid_schema_version_header() -> async_graphql::Error {
    async_graphql::Error::new("Invalid X-Blokli-Schema-Version header: expected a non-negative integer")
        .extend_with(|_, e| e.set("code", codes::INVALID_SCHEMA_VERSION_HEADER))
}

/// Adapts the shared query-error taxonomy for GraphQL surfaces that cannot return unions.
pub fn graphql_error(error: QueryFailedError) -> async_graphql::Error {
    let code = error.code;
    async_graphql::Error::new(error.message).extend_with(|_, extensions| extensions.set("code", code))
}

/// Creates a top-level error when a subscription cannot guarantee lossless delivery.
pub fn graphql_subscription_lagged_error(stream: &str, missed: impl std::fmt::Display) -> async_graphql::Error {
    async_graphql::Error::new(messages::subscription_lagged(stream, missed))
        .extend_with(|_, extensions| extensions.set("code", codes::SUBSCRIPTION_LAGGED))
}

/// Creates an async_graphql::Error for a resume cursor that is ahead of the indexed position
pub fn cursor_ahead_of_index(
    cursor_block: impl std::fmt::Display,
    indexed_block: impl std::fmt::Display,
) -> async_graphql::Error {
    async_graphql::Error::new(messages::cursor_ahead_of_index(cursor_block, indexed_block))
        .extend_with(|_, extensions| extensions.set("code", codes::CURSOR_AHEAD_OF_INDEX))
}

/// Creates an async_graphql::Error for an out-of-range confirmations value
pub fn invalid_confirmations(value: impl std::fmt::Display, max: u64) -> async_graphql::Error {
    async_graphql::Error::new(messages::invalid_confirmations(value, max))
        .extend_with(|_, extensions| extensions.set("code", codes::INVALID_CONFIRMATIONS))
}

/// Creates an async_graphql::Error when an optional server feature is disabled
pub fn feature_disabled(feature: &str) -> async_graphql::Error {
    async_graphql::Error::new(messages::feature_disabled(feature))
        .extend_with(|_, extensions| extensions.set("code", codes::FEATURE_DISABLED))
}

/// Creates an async_graphql::Error for a transaction tracking ID that is not present on this server.
pub fn transaction_not_found(transaction_id: impl std::fmt::Display) -> async_graphql::Error {
    async_graphql::Error::new(messages::not_found("Transaction", transaction_id))
        .extend_with(|_, e| e.set("code", codes::NOT_FOUND))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_broadcast_error_codes_recognised_refusals() {
        let cases = [
            ("RPC error: nonce too low", codes::NONCE_TOO_LOW),
            (
                "RPC error: replacement transaction underpriced",
                codes::REPLACEMENT_UNDERPRICED,
            ),
            (
                "RPC error: max fee per gas less than block base fee",
                codes::FEE_TOO_LOW,
            ),
            (
                "RPC error: insufficient funds for gas * price + value",
                codes::INSUFFICIENT_FUNDS,
            ),
            ("RPC error: error sending request for url", codes::RPC_ERROR),
        ];
        for (message, code) in cases {
            let error = rpc_broadcast_error(message);
            assert_eq!(error.code, code, "{message}");
            assert_eq!(error.message, message);
        }
    }

    #[test]
    fn synchronized_read_timeout_is_reported_as_a_timeout() {
        let error = synchronized_read_timed_out("chain_info query", Duration::from_secs(2));

        assert_eq!(error.code, codes::TIMEOUT);
        assert_eq!(
            error.message,
            "chain_info query did not complete within 2s while synchronized with the indexer; retry later"
        );

        let error = synchronized_read_lock_timed_out("chain_info query", Duration::from_secs(30));

        assert_eq!(error.code, codes::TIMEOUT);
        assert_eq!(
            error.message,
            "chain_info query could not start within 30s because the indexer is busy; retry later"
        );
    }

    #[test]
    fn snapshot_queue_timeout_is_reported_as_a_timeout() {
        let error = snapshot_queue_timed_out(Duration::from_secs(10));

        assert_eq!(error.code, codes::TIMEOUT);
        assert_eq!(
            error.message,
            "Too many subscriptions are loading their initial state; none became free within 10s, retry later"
        );
    }
}
