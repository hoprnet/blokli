use hopr_bindings::exports::alloy::{
    contract::Error as AlloyContractError,
    primitives::U256,
    providers::{MulticallError, PendingTransactionError},
    signers::Error as AlloySignerError,
    transports::{RpcError as AlloyRpcError, TransportErrorKind},
};
use hopr_types::crypto::prelude::Hash;
/// Errors produced by this crate and other error-related types.
use thiserror::Error;

use crate::tip::TipError;

/// Enumerates different errors produced by this crate.
#[derive(Error, Debug)]
pub enum RpcError {
    #[error(transparent)]
    AlloyRpcError(#[from] AlloyRpcError<TransportErrorKind>),

    #[error(transparent)]
    AlloyContractError(#[from] AlloyContractError),

    #[error(transparent)]
    MulticallError(#[from] MulticallError),

    #[error(transparent)]
    LogConversionError(#[from] LogConversionError),

    #[error(transparent)]
    SignerError(#[from] AlloySignerError),

    #[error("multicall inner failure at {0}: {1}")]
    MulticallFailure(usize, String),

    #[error(transparent)]
    PendingTransactionError(#[from] PendingTransactionError),

    #[error("transaction with hash {0} failed on-chain")]
    TransactionFailed(Hash),

    #[error("transaction with hash {0} not found")]
    TransactionNotFound(Hash),

    #[error("filter does not contain any criteria")]
    FilterIsEmpty,

    #[error("transaction submission to the RPC provider timed out")]
    Timeout,

    #[error("Safe nonce value {0} exceeds maximum u64 value")]
    SafeNonceOverflow(U256),

    #[error(transparent)]
    TipError(#[from] TipError),

    #[error("unknown error: {0}")]
    Other(String),
}

impl RpcError {
    /// Whether the request failed for a transient transport reason, without the node producing a
    /// JSON-RPC answer.
    ///
    /// These are the failures worth retrying until the endpoint recovers: the request itself was
    /// not rejected, so sending the same request again later can succeed. A transport failure with
    /// a permanent cause, such as a 401 or 404 status or a node that cannot serve subscriptions, is
    /// not included, and neither is a JSON-RPC error response: the node answered.
    pub fn is_transient_transport_error(&self) -> bool {
        match self {
            RpcError::AlloyRpcError(error) => is_transient_transport_kind(error),
            RpcError::AlloyContractError(AlloyContractError::TransportError(error)) => {
                is_transient_transport_kind(error)
            }
            _ => false,
        }
    }

    /// Whether the node rejected a read because it no longer has the state of the requested block
    /// (pruned or non-archive node). Re-reading at a newer block can succeed.
    pub fn is_state_pruned(&self) -> bool {
        let message = self.to_string().to_lowercase();
        [
            "missing trie node",
            "state already discarded",
            "historical state",
            "old data not available",
            "state is not available",
            "pruned",
        ]
        .iter()
        .any(|needle| message.contains(needle))
    }
}

pub type Result<T> = std::result::Result<T, RpcError>;

/// Whether a transport error reports a condition that can clear on its own.
fn is_transient_transport_kind(error: &AlloyRpcError<TransportErrorKind>) -> bool {
    let AlloyRpcError::Transport(kind) = error else {
        return false;
    };

    match kind {
        // A connection or IO failure, including the retry layer giving up with its
        // "max retries exceeded" error.
        TransportErrorKind::Custom(_) => true,
        // A batch response lost an item; alloy asks for the batch to be sent again.
        TransportErrorKind::MissingBatchResponse(_) => true,
        // Covers a plain HTTP error and one that carries a `Retry-After` header. Only statuses a
        // provider uses for a transient condition are listed: a 500 or 501 is usually
        // deterministic, and the indexer replays these without limit.
        kind => kind
            .as_http_error()
            .is_some_and(|error| matches!(error.status, 408 | 429 | 502 | 503 | 504)),
    }
}

/// Error abstraction for `HttpRequestor`.
#[derive(Error, Clone, Debug, PartialEq)]
pub enum HttpRequestError {
    #[error("connection timed out")]
    Timeout,

    #[error("http error - status {0}")]
    HttpError(http::StatusCode),

    #[error("io error when performing http request: {0}")]
    TransportError(String),

    #[error("unrecognized error: {0}")]
    UnknownError(String),
}

#[derive(Debug, thiserror::Error)]
pub enum LogConversionError {
    #[error("Missing transaction index")]
    MissingTransactionIndex,
    #[error("Missing block number")]
    MissingBlockNumber,
    #[error("Missing block hash")]
    MissingBlockHash,
    #[error("Missing log index")]
    MissingLogIndex,
    #[error("Missing transaction hash")]
    MissingTransactionHash,
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, time::Duration};

    use hopr_bindings::exports::alloy::{
        rpc::json_rpc::{ErrorPayload, Id},
        transports::HttpError,
    };

    use super::*;

    fn http_error(status: u16) -> RpcError {
        RpcError::AlloyRpcError(TransportErrorKind::http_error(status, String::new()))
    }

    fn http_error_with_retry_after(status: u16) -> RpcError {
        RpcError::AlloyRpcError(AlloyRpcError::Transport(TransportErrorKind::HttpErrorWithRetryAfter {
            error: HttpError {
                status,
                body: String::new(),
            },
            retry_after: Duration::from_secs(1),
        }))
    }

    #[test]
    fn test_transient_transport_errors_are_classified_by_their_cause() {
        let cases = [
            ("502 from a gateway", http_error(502), true),
            ("503 from a provider", http_error(503), true),
            ("503 with a retry-after header", http_error_with_retry_after(503), true),
            ("408 request timeout", http_error(408), true),
            ("429 rate limit", http_error(429), true),
            (
                "connection failure",
                RpcError::AlloyRpcError(TransportErrorKind::custom_str("connection reset by peer")),
                true,
            ),
            (
                "missing batch response",
                RpcError::AlloyRpcError(TransportErrorKind::missing_batch_response(Id::Number(0))),
                true,
            ),
            (
                "503 wrapped by a contract call",
                RpcError::AlloyContractError(AlloyContractError::TransportError(TransportErrorKind::http_error(
                    503,
                    String::new(),
                ))),
                true,
            ),
            ("401 unauthorized", http_error(401), false),
            ("404 not found", http_error(404), false),
            ("500 internal server error", http_error(500), false),
            ("501 not implemented", http_error(501), false),
            ("505 version not supported", http_error(505), false),
            (
                "non-retryable transport error",
                RpcError::AlloyRpcError(TransportErrorKind::non_retryable_str("method not supported")),
                false,
            ),
            (
                "node that cannot serve subscriptions",
                RpcError::AlloyRpcError(TransportErrorKind::pubsub_unavailable()),
                false,
            ),
            (
                "JSON-RPC error response",
                RpcError::AlloyRpcError(AlloyRpcError::ErrorResp(ErrorPayload {
                    code: -32000,
                    message: Cow::Borrowed("execution reverted"),
                    data: None,
                })),
                false,
            ),
        ];

        for (name, error, expected) in cases {
            assert_eq!(error.is_transient_transport_error(), expected, "{name}");
        }
    }
}
