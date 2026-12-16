//! Due to the migration of the RPC client to the `alloy` crate, this module contains implementation
//! and parameters of client layers. The underlying HTTP transport layer is defined in `transport.rs`.
//!
//! Extended layers of RPC clients:
//! - Replace the legacy retry backoff layer with [`InstrumentedRetryBackoffLayer`], which records the number of retries
//!   per packet. The backoff calculation still needs to be improved, as the number of retries is not passed to the
//!   `backoff_hint` method.
//! - Add Metrics Layer
//! - Add Snapshot Layer
//! - Use tokio runtime for most of the tests
//!
//! This module contains defalut gas estimation constants for EIP-1559 for Gnosis chain,
use std::{
    error::Error as StdError,
    fmt::Debug,
    fs::File,
    future::IntoFuture,
    io::{BufWriter, Error, ErrorKind, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use futures::{FutureExt, StreamExt};
use futures_timer::Delay;
/// as GasOracleMiddleware middleware is migrated to GasFiller
use hopr_bindings::exports::alloy::eips::eip1559::Eip1559Estimation;
use hopr_bindings::exports::alloy::{
    network::{EthereumWallet, Network, TransactionBuilder},
    node_bindings::AnvilInstance,
    primitives::utils::parse_units,
    providers::{
        Identity, Provider, ProviderBuilder, RootProvider, SendableTx,
        fillers::{
            BlobGasFiller, ChainIdFiller, FillProvider, FillerControlFlow, GasFiller, JoinFill, NonceFiller, TxFiller,
            WalletFiller,
        },
    },
    rpc::{
        client::ClientBuilder,
        json_rpc::{ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload},
    },
    signers::local::PrivateKeySigner,
    transports::{
        HttpError, TransportError, TransportErrorKind, TransportFut, TransportResult, http::ReqwestTransport,
        layers::RetryPolicy,
    },
};
use hopr_types::crypto::keypairs::Keypair;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};
use tower::{Layer, Service};
use tracing::{error, trace};
use url::Url;
use validator::Validate;

/// Gas estimation constants for EIP-1559 for Gnosis chain.
/// These values are used to estimate the gas price for transactions.
/// As GasOracleMiddleware is migrated to GasFiller, they are replaced with
/// default values.
pub const EIP1559_FEE_ESTIMATION_DEFAULT_MAX_FEE_GNOSIS: u128 = 3_000_000_000;
pub const EIP1559_FEE_ESTIMATION_DEFAULT_PRIORITY_FEE_GNOSIS: u128 = 100_000_000;

#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::telemetry::{MultiCounter, MultiHistogram};

use crate::{rpc::DEFAULT_GAS_ORACLE_URL, transport::HttpRequestor};

#[derive(Debug)]
struct SnapshotIoError {
    action: &'static str,
    file: String,
    source: Error,
}

impl std::fmt::Display for SnapshotIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} '{}': {}", self.action, self.file, self.source)
    }
}

impl StdError for SnapshotIoError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
struct SnapshotSerdeError {
    action: &'static str,
    file: String,
    source: serde_yaml::Error,
}

impl std::fmt::Display for SnapshotSerdeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} '{}': {}", self.action, self.file, self.source)
    }
}

impl StdError for SnapshotSerdeError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.source)
    }
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_COUNT_RPC_CALLS: Option<MultiCounter> = MultiCounter::new(
        "blokli_rpc_call_count",
        "Number of Ethereum RPC calls over HTTP and their result",
        &["call", "result"]
    )
    .inspect_err(|error| error!(%error, metric = "blokli_rpc_call_count", "failed to register telemetry metric"))
    .ok();
    static ref METRIC_RPC_CALLS_TIMING: Option<MultiHistogram> = MultiHistogram::new(
        "blokli_rpc_call_time_sec",
        "Timing of RPC calls over HTTP in seconds",
        vec![0.1, 0.5, 1.0, 2.0, 5.0, 7.0, 10.0],
        &["call"]
    )
    .inspect_err(|error| error!(%error, metric = "blokli_rpc_call_time_sec", "failed to register telemetry metric"))
    .ok();
    static ref METRIC_RETRIES_PER_RPC_CALL: Option<MultiHistogram> = MultiHistogram::new(
        "blokli_retries_per_rpc_call",
        "Number of retries per RPC call",
        vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0],
        &["call"]
    )
    .inspect_err(|error| error!(%error, metric = "blokli_retries_per_rpc_call", "failed to register telemetry metric"))
    .ok();
}

/// Longest `Retry-After` delay the client honours.
///
/// A provider's hint is followed up to this limit, so short rate-limit delays are respected. A
/// longer hint is cut to this limit: one RPC call can retry more than once, and a long wait inside
/// it would hold the indexer's processing lock past the deadline of synchronized reads. A longer
/// outage instead reaches the indexer's batch replay, which releases that lock while it waits.
const MAX_RETRY_AFTER_HINT: Duration = Duration::from_secs(5);

/// Defines a default retry policy suitable for `RpcClient`.
/// This is a reimplementation of the legacy "retry policy suitable for `JsonRpcProviderClient`"
///
/// This retry policy distinguishes between 4 types of RPC request failures:
/// - JSON RPC error (based on error code)
/// - HTTP error (based on HTTP status)
/// - Transport error (e.g. connection timeout)
/// - Serde error (some of these are treated as JSON RPC error above, if an error code can be obtained).
///
/// Only part of this policy is used by [`InstrumentedRetryBackoffLayer`]:
/// - `retryable_json_rpc_errors` and `retryable_http_errors` (plus transport errors) decide whether a failure is
///   retried, through [`RetryPolicy::should_retry`].
///
/// The retry count, the delay between retries and the compute-unit pacing come from the layer arguments
/// (`max_rate_limit_retries`, `initial_backoff`, `compute_units_per_second`). [`RetryPolicy::backoff_hint`] returns the
/// server's `Retry-After` when the error carries one, capped at a few seconds, and the layer falls back to its
/// `initial_backoff` otherwise. `min_retries`, `initial_backoff`, `backoff_coefficient`, `max_retry_queue_size` and
/// `backoff_on_transport_errors` of this struct are kept for configuration compatibility but have no effect in this
/// layer: there is no exponential backoff, and transport errors are retried with the same delay as any other retryable
/// error.
///
/// Batch retry semantics differ from alloy 2.5.0's `RetryBackoffLayer`, so the two layers are not interchangeable.
/// A batch response is retried only when every item failed with a retryable error. A mixed batch (any item succeeded
/// or failed with a non-retryable error) is returned intact after one attempt, and never contributes retries to the
/// metric. Alloy instead retries when the first in-order item error is retryable, and drops the successful items once
/// the retries are exhausted.
#[serde_as]
#[derive(Clone, Debug, PartialEq, smart_default::SmartDefault, Serialize, Deserialize, Validate)]
pub struct DefaultRetryPolicy {
    /// Minimum number of retries of any error, regardless the error code.
    ///
    /// Default is 0.
    #[validate(range(min = 0))]
    #[default(Some(0))]
    pub min_retries: Option<u32>,

    /// Initial wait before retries.
    ///
    /// NOTE: Transport and connection errors (such as connection timeouts) are retried at
    /// a constant rate (no backoff) with this delay if `backoff_on_transport_errors` is not set.
    ///
    /// Default is 1 second.
    #[default(Duration::from_secs(1))]
    pub initial_backoff: Duration,

    /// Backoff coefficient by which will be each retry multiplied.
    ///
    /// Must be non-negative. If set to `0`, no backoff will be applied and the
    /// requests will be retried at a constant rate.
    ///
    /// Default is 0.3
    #[validate(range(min = 0.0))]
    #[default(0.3)]
    pub backoff_coefficient: f64,
    /// Maximum backoff value.
    ///
    /// Once reached, the requests will be retried at a constant rate with this timeout.
    ///
    /// Default is 30 seconds.
    #[default(Duration::from_secs(30))]
    pub max_backoff: Duration,
    /// Indicates whether to also apply backoff to transport and connection errors (such as connection timeouts).
    ///
    /// Default is false.
    pub backoff_on_transport_errors: bool,
    /// List of JSON RPC errors that should be retried with backoff
    ///
    /// Once the client's retries run out, a listed code reaches the indexer as a transport error,
    /// which the indexer replays without limit. Only transient codes belong here.
    ///
    /// Default is \[429, -32005, -32016\]
    #[default(_code = "vec![-32005, -32016, 429]")]
    pub retryable_json_rpc_errors: Vec<i64>,

    /// List of HTTP errors that should be retried with backoff.
    ///
    /// Default is \[429, 502, 503, 504\]
    #[serde_as(as = "Vec<DisplayFromStr>")]
    #[default(_code = "vec![http::StatusCode::TOO_MANY_REQUESTS,http::StatusCode::BAD_GATEWAY,\
                       http::StatusCode::SERVICE_UNAVAILABLE,http::StatusCode::GATEWAY_TIMEOUT]")]
    pub retryable_http_errors: Vec<http::StatusCode>,

    /// Maximum number of different requests that are being retried at the same time.
    ///
    /// If any additional request fails after this number is attained, it won't be retried.
    ///
    /// Default is 100
    #[validate(range(min = 5))]
    #[default = 100]
    pub max_retry_queue_size: u32,
}

impl DefaultRetryPolicy {
    fn is_retryable_json_rpc_errors(&self, rpc_err: &ErrorPayload) -> bool {
        self.retryable_json_rpc_errors.contains(&rpc_err.code)
    }

    fn is_retryable_http_errors(&self, http_err: &HttpError) -> bool {
        let status_code = match http::StatusCode::try_from(http_err.status) {
            Ok(status_code) => status_code,
            Err(_) => return false,
        };
        self.retryable_http_errors.contains(&status_code)
    }
}

impl RetryPolicy for DefaultRetryPolicy {
    fn should_retry(&self, err: &TransportError) -> bool {
        match err {
            // There was a transport-level error. This is either a non-retryable error,
            // or a server error that should be retried.
            TransportError::Transport(err) => {
                match err {
                    // Missing batch response errors can be retried.
                    TransportErrorKind::MissingBatchResponse(_) => true,
                    // `as_http_error` also covers `HttpErrorWithRetryAfter`, which is how a 429 or
                    // 503 response that carries a `Retry-After` header arrives.
                    kind => match kind.as_http_error() {
                        Some(http_err) => http_err.is_rate_limit_err() || self.is_retryable_http_errors(http_err),
                        None => {
                            matches!(kind, TransportErrorKind::Custom(err) if err.to_string().contains("429 Too Many Requests"))
                        }
                    },
                }
            }
            // The transport could not serialize the error itself. The request was malformed from
            // the start.
            TransportError::SerError(_) => false,
            TransportError::DeserError { text, .. } => {
                if let Ok(resp) = serde_json::from_str::<ErrorPayload>(text) {
                    return self.is_retryable_json_rpc_errors(&resp);
                }

                // some providers send invalid JSON RPC in the error case (no `id:u64`), but the
                // text should be a `JsonRpcError`
                #[derive(Deserialize)]
                struct Resp {
                    error: ErrorPayload,
                }

                if let Ok(resp) = serde_json::from_str::<Resp>(text) {
                    return self.is_retryable_json_rpc_errors(&resp.error);
                }

                false
            }
            TransportError::ErrorResp(err) => self.is_retryable_json_rpc_errors(err),
            TransportError::NullResp => true,
            _ => false,
        }
    }

    // TODO(#7140): original implementation requires input param of `num_retries`
    // next_backoff = initial_backoff * (1 + backoff_coefficient)^(num_retries - 1)
    fn backoff_hint(&self, error: &TransportError) -> Option<Duration> {
        let TransportError::Transport(kind) = error else {
            return None;
        };

        kind.retry_after()
            .map(|retry_after| retry_after.min(MAX_RETRY_AFTER_HINT))
    }
}

#[derive(Debug, Clone)]
pub struct ZeroRetryPolicy;
impl RetryPolicy for ZeroRetryPolicy {
    fn should_retry(&self, _err: &TransportError) -> bool {
        false
    }

    fn backoff_hint(&self, _error: &TransportError) -> Option<Duration> {
        None
    }
}

/// Retry layer that follows Alloy's retry and compute-budget behavior for single requests while
/// recording the number of retries for each completed packet (one observation per single request,
/// one labelled `batch` per batch). Batch retry semantics differ, see [`DefaultRetryPolicy`].
#[derive(Debug, Clone)]
pub struct InstrumentedRetryBackoffLayer<P> {
    max_rate_limit_retries: u32,
    initial_backoff: u64,
    compute_units_per_second: u64,
    policy: P,
}

impl<P> InstrumentedRetryBackoffLayer<P> {
    /// Builds the layer from an explicit retry policy.
    ///
    /// # Arguments
    ///
    /// * `max_rate_limit_retries` - How many times a retryable request is retried before failing
    /// * `initial_backoff` - Fallback delay in milliseconds when the policy offers no backoff hint
    /// * `compute_units_per_second` - Provider compute budget used to pace queued retries
    /// * `policy` - Decides which transport errors are worth retrying
    ///
    /// # Examples
    ///
    /// ```ignore
    /// # use blokli_chain_rpc::client::{DefaultRetryPolicy, InstrumentedRetryBackoffLayer};
    /// let layer = InstrumentedRetryBackoffLayer::new_with_policy(
    ///     5,
    ///     100,
    ///     100,
    ///     DefaultRetryPolicy::default(),
    /// );
    /// let client = ClientBuilder::default().layer(layer).transport(transport, false);
    /// ```
    pub const fn new_with_policy(
        max_rate_limit_retries: u32,
        initial_backoff: u64,
        compute_units_per_second: u64,
        policy: P,
    ) -> Self {
        Self {
            max_rate_limit_retries,
            initial_backoff,
            compute_units_per_second,
            policy,
        }
    }
}

impl<S, P> Layer<S> for InstrumentedRetryBackoffLayer<P>
where
    P: RetryPolicy + Clone,
{
    type Service = InstrumentedRetryBackoffService<S, P>;

    fn layer(&self, inner: S) -> Self::Service {
        InstrumentedRetryBackoffService {
            inner,
            max_rate_limit_retries: self.max_rate_limit_retries,
            initial_backoff: self.initial_backoff,
            compute_units_per_second: self.compute_units_per_second,
            policy: self.policy.clone(),
            requests_enqueued: Arc::new(AtomicU32::new(0)),
        }
    }
}

/// The [`tower::Service`] that [`InstrumentedRetryBackoffLayer`] wraps around a transport.
///
/// This is not constructed directly; it is the layer's associated service type, produced by
/// [`Layer::layer`] and named here only because it appears in that public signature. It retries
/// requests the policy considers retryable, paces those retries against the provider's compute
/// budget, and records the retry count once for each completed packet.
///
/// A batch response is retried as a whole only when every item failed with a retryable error.
/// Otherwise the packet is returned intact and each call reads its own response, so a failing
/// item does not fail the rest of the batch. Retryable item errors in such a mixed batch are not
/// retried and reach their calls as is.
///
/// # Examples
///
/// ```ignore
/// # use blokli_chain_rpc::client::{DefaultRetryPolicy, InstrumentedRetryBackoffLayer};
/// // Obtained by applying the layer, never built by hand:
/// let client = ClientBuilder::default()
///     .layer(InstrumentedRetryBackoffLayer::new_with_policy(5, 100, 100, DefaultRetryPolicy::default()))
///     .transport(transport, false);
/// ```
#[derive(Debug, Clone)]
pub struct InstrumentedRetryBackoffService<S, P> {
    inner: S,
    max_rate_limit_retries: u32,
    initial_backoff: u64,
    compute_units_per_second: u64,
    policy: P,
    requests_enqueued: Arc<AtomicU32>,
}

#[derive(Debug)]
struct QueuedRetryRequest {
    requests_enqueued: Arc<AtomicU32>,
}

impl QueuedRetryRequest {
    fn new(requests_enqueued: Arc<AtomicU32>) -> (Self, u64) {
        let ahead_in_queue = requests_enqueued.fetch_add(1, Ordering::SeqCst) as u64;
        (Self { requests_enqueued }, ahead_in_queue)
    }
}

impl Drop for QueuedRetryRequest {
    fn drop(&mut self) {
        self.requests_enqueued.fetch_sub(1, Ordering::SeqCst);
    }
}

fn compute_retry_queue_delay_secs(
    compute_units_per_second: u64,
    current_queued_requests: u64,
    ahead_in_queue: u64,
) -> u64 {
    const AVERAGE_REQUEST_COST: u64 = 20;

    let request_capacity_per_second = compute_units_per_second.saturating_div(AVERAGE_REQUEST_COST).max(1);
    if current_queued_requests > request_capacity_per_second {
        current_queued_requests
            .min(ahead_in_queue)
            .saturating_div(request_capacity_per_second)
    } else {
        0
    }
}

/// Returns the error to retry a batch response on, or `None` to hand the packet back as is.
///
/// A batch is retried only when every item failed with a retryable error, which is what a
/// rate-limited batch looks like. As soon as one item succeeded or failed with a non-retryable
/// error, the packet is returned intact so each call reads its own response: retrying would
/// resend the items that already got an answer, and exhausting the retries would replace their
/// results with the retry error. Checking every item keeps the outcome independent of the
/// order in which the provider lists them.
fn retryable_batch_error<P: RetryPolicy>(policy: &P, items: &[Response]) -> Option<TransportError> {
    let mut first_error = None;
    for item in items {
        let error = TransportError::ErrorResp(item.payload.as_error()?.clone());
        if !policy.should_retry(&error) {
            return None;
        }
        first_error.get_or_insert(error);
    }
    first_error
}

/// Label under which a batch packet is recorded.
const BATCH_METRIC_LABEL: &str = "batch";

/// Records the retries of one packet: once per packet, labelled by method for a single request
/// and by [`BATCH_METRIC_LABEL`] for a batch.
#[cfg(all(feature = "telemetry", not(test)))]
fn record_rpc_retries(label: &str, retry_count: u32) {
    if let Some(metric) = METRIC_RETRIES_PER_RPC_CALL.as_ref() {
        metric.observe(&[label], f64::from(retry_count));
    }
}

#[cfg(test)]
thread_local! {
    /// Observations recorded on the current thread, as `(label, retries)`. Tests run on a
    /// current-thread runtime, so each test sees only its own observations.
    static RECORDED_RETRIES: std::cell::RefCell<Vec<(String, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_rpc_retries(label: &str, retry_count: u32) {
    RECORDED_RETRIES.with(|recorded| recorded.borrow_mut().push((label.to_owned(), retry_count)));
}

#[cfg(not(any(test, feature = "telemetry")))]
fn record_rpc_retries(_label: &str, _retry_count: u32) {}

impl<S, P> Service<RequestPacket> for InstrumentedRetryBackoffService<S, P>
where
    S: Service<RequestPacket, Future = TransportFut<'static>, Error = TransportError> + Send + 'static + Clone,
    P: RetryPolicy + Clone + 'static,
{
    type Error = TransportError;
    type Future = TransportFut<'static>;
    type Response = ResponsePacket;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let metric_label = match &request {
            RequestPacket::Single(single_request) => single_request.method().to_owned(),
            RequestPacket::Batch(_) => BATCH_METRIC_LABEL.to_owned(),
        };
        let inner = self.inner.clone();
        let this = self.clone();
        let mut inner = std::mem::replace(&mut self.inner, inner);

        Box::pin(async move {
            let (_queued_request, ahead_in_queue) = QueuedRetryRequest::new(this.requests_enqueued.clone());
            let mut retry_count = 0;

            loop {
                let error = match inner.call(request.clone()).await {
                    Ok(response) => {
                        let error = match &response {
                            ResponsePacket::Single(_) => response
                                .as_error()
                                .map(|error| TransportError::ErrorResp(error.clone())),
                            ResponsePacket::Batch(items) => retryable_batch_error(&this.policy, items),
                        };

                        match error {
                            Some(error) => error,
                            None => {
                                record_rpc_retries(&metric_label, retry_count);
                                return Ok(response);
                            }
                        }
                    }
                    Err(error) => error,
                };

                if !this.policy.should_retry(&error) {
                    record_rpc_retries(&metric_label, retry_count);
                    return Err(error);
                }

                if retry_count >= this.max_rate_limit_retries {
                    record_rpc_retries(&metric_label, retry_count);
                    return Err(TransportErrorKind::custom_str(&format!("Max retries exceeded {error}")));
                }
                retry_count += 1;

                let current_queued_requests = this.requests_enqueued.load(Ordering::SeqCst) as u64;
                let retry_delay = this
                    .policy
                    .backoff_hint(&error)
                    .unwrap_or_else(|| Duration::from_millis(this.initial_backoff));
                let queue_delay = Duration::from_secs(compute_retry_queue_delay_secs(
                    this.compute_units_per_second,
                    current_queued_requests,
                    ahead_in_queue,
                ));

                trace!(
                    %error,
                    retry_count,
                    retry_delay_ms = retry_delay.as_millis(),
                    queue_delay_ms = queue_delay.as_millis(),
                    "retrying RPC request"
                );
                Delay::new(retry_delay.saturating_add(queue_delay)).await;
            }
        })
    }
}

/// Generic [`GasOracle`] gas price categories.
#[derive(Clone, Copy, Default, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum GasCategory {
    SafeLow,
    #[default]
    Standard,
    Fast,
    Fastest,
}

/// Use the underlying gas tracker API of GnosisScan to populate the gas price.
/// It returns gas price in gwei.
/// It implements the `GasOracle` trait.
/// If no Oracle URL is given, it returns no values.
#[derive(Clone, Debug)]
pub struct GasOracleFiller<C> {
    client: C,
    url: Url,
    gas_category: GasCategory,
    fallback_max_fee_per_gas: u128,
    fallback_max_priority_fee_per_gas: u128,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct GasOracleResponse {
    pub status: String,
    pub message: String,
    pub result: GasOracleResponseResult,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct GasOracleResponseResult {
    pub last_block: String,
    pub safe_gas_price: String,
    pub propose_gas_price: String,
    pub fast_gas_price: String,
}

impl GasOracleResponse {
    #[inline]
    pub fn gas_from_category(&self, gas_category: GasCategory) -> String {
        self.result.gas_from_category(gas_category)
    }
}

impl GasOracleResponseResult {
    fn gas_from_category(&self, gas_category: GasCategory) -> String {
        match gas_category {
            GasCategory::SafeLow => self.safe_gas_price.clone(),
            GasCategory::Standard => self.propose_gas_price.clone(),
            GasCategory::Fast => self.fast_gas_price.clone(),
            GasCategory::Fastest => self.fast_gas_price.clone(),
        }
    }
}

impl<C> GasOracleFiller<C>
where
    C: HttpRequestor + Clone,
{
    /// Same as [`Self::new`] but with a custom [`Client`].
    ///
    /// # Arguments
    /// * `client` - HTTP client for making gas oracle requests
    /// * `url` - Optional gas oracle URL (defaults to Gnosis chain oracle)
    /// * `fallback_max_fee_per_gas` - Fallback max fee per gas for EIP-1559 transactions (in wei)
    /// * `fallback_max_priority_fee_per_gas` - Fallback max priority fee per gas for EIP-1559 transactions (in wei)
    ///
    /// # Errors
    ///
    /// Returns [`url::ParseError`] if `url` is `None` and the built-in [`DEFAULT_GAS_ORACLE_URL`]
    /// cannot be parsed.
    ///
    /// # Migration
    ///
    /// This used to return `Self` and parse [`DEFAULT_GAS_ORACLE_URL`] with an `expect`. Callers
    /// must now handle the returned [`Result`].
    pub fn new(
        client: C,
        url: Option<Url>,
        fallback_max_fee_per_gas: u128,
        fallback_max_priority_fee_per_gas: u128,
    ) -> std::result::Result<Self, url::ParseError> {
        Ok(Self {
            client,
            url: match url {
                Some(url) => url,
                None => Url::parse(DEFAULT_GAS_ORACLE_URL)?,
            },
            gas_category: GasCategory::Standard,
            fallback_max_fee_per_gas,
            fallback_max_priority_fee_per_gas,
        })
    }

    /// Sets the gas price category to be used when fetching the gas price.
    pub fn category(mut self, gas_category: GasCategory) -> Self {
        self.gas_category = gas_category;
        self
    }

    /// Perform a request to the gas price API and deserialize the response.
    pub async fn query(&self) -> Result<GasOracleResponse, TransportError> {
        let raw_value = self
            .client
            .http_get(self.url.as_str())
            .await
            .map_err(TransportErrorKind::custom)?;

        let parsed: GasOracleResponse = serde_json::from_slice(raw_value.as_ref()).map_err(|e| {
            error!(%e, "failed to deserialize gas price API response");
            TransportErrorKind::Custom("failed to deserialize gas price API response".into())
        })?;

        Ok(parsed)
    }

    async fn prepare_legacy<P, N>(&self, provider: &P, tx: &N::TransactionRequest) -> TransportResult<GasOracleFillable>
    where
        P: Provider<N>,
        N: Network,
    {
        let gas_limit_fut = tx.gas_limit().map_or_else(
            || provider.estimate_gas(tx.clone()).into_future().right_future(),
            |gas_limit| async move { Ok(gas_limit) }.left_future(),
        );

        let res_fut = self.query();

        // Run both futures concurrently
        let (gas_limit, res) = futures::try_join!(gas_limit_fut, res_fut)?;

        // // Await the future to get the gas limit
        // let gas_limit = gas_limit_fut.await?;

        // let res = self.query().await?;
        let gas_price_in_gwei = res.gas_from_category(self.gas_category);
        let gas_price = parse_units(&gas_price_in_gwei, "gwei")
            .map_err(|e| TransportErrorKind::custom_str(&format!("Failed to parse gwei from gas oracle: {e}")))?;
        let gas_price_in_128: u128 = gas_price
            .get_absolute()
            .try_into()
            .map_err(|_| TransportErrorKind::custom_str("Conversion overflow"))?;

        Ok(GasOracleFillable::Legacy {
            gas_limit,
            gas_price: tx.gas_price().unwrap_or(gas_price_in_128),
        })
    }

    async fn prepare_1559<P, N>(&self, provider: &P, tx: &N::TransactionRequest) -> TransportResult<GasOracleFillable>
    where
        P: Provider<N>,
        N: Network,
    {
        let gas_limit_fut = tx.gas_limit().map_or_else(
            || provider.estimate_gas(tx.clone()).into_future().right_future(),
            |gas_limit| async move { Ok(gas_limit) }.left_future(),
        );

        // Await the future to get the gas limit
        let gas_limit = gas_limit_fut.await?;

        Ok(GasOracleFillable::Eip1559 {
            gas_limit,
            estimate: self.estimate_eip1559_fees(),
        })
    }

    // Returns fallback (max_fee_per_gas, max_priority_fee_per_gas)
    // Due to foundry being unable to estimate EIP-1559 fees for L2s https://github.com/foundry-rs/foundry/issues/5709,
    // fallback values are returned. For Gnosis chain, the default fallback is (3 gwei, 0.1 gwei).
    fn estimate_eip1559_fees(&self) -> Eip1559Estimation {
        Eip1559Estimation {
            max_fee_per_gas: self.fallback_max_fee_per_gas,
            max_priority_fee_per_gas: self.fallback_max_priority_fee_per_gas,
        }
    }
}

/// An enum over the different types of gas fillable.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GasOracleFillable {
    Legacy {
        gas_limit: u64,
        gas_price: u128,
    },
    Eip1559 {
        gas_limit: u64,
        estimate: Eip1559Estimation,
    },
}

impl<N, C> TxFiller<N> for GasOracleFiller<C>
where
    N: Network,
    C: HttpRequestor + Clone,
{
    type Fillable = GasOracleFillable;

    fn status(&self, tx: &<N as Network>::TransactionRequest) -> FillerControlFlow {
        // legacy and eip2930 tx
        if tx.gas_price().is_some() && tx.gas_limit().is_some() {
            return FillerControlFlow::Finished;
        }

        // eip1559
        if tx.max_fee_per_gas().is_some() && tx.max_priority_fee_per_gas().is_some() && tx.gas_limit().is_some() {
            return FillerControlFlow::Finished;
        }

        FillerControlFlow::Ready
    }

    fn fill_sync(&self, _tx: &mut SendableTx<N>) {}

    async fn prepare<P>(&self, provider: &P, tx: &<N as Network>::TransactionRequest) -> TransportResult<Self::Fillable>
    where
        P: Provider<N>,
    {
        if tx.gas_price().is_some() {
            self.prepare_legacy(provider, tx).await
        } else {
            match self.prepare_1559(provider, tx).await {
                // fallback to legacy
                Ok(estimate) => Ok(estimate),
                Err(e) => Err(e),
            }
        }
    }

    async fn fill(&self, fillable: Self::Fillable, mut tx: SendableTx<N>) -> TransportResult<SendableTx<N>> {
        if let Some(builder) = tx.as_mut_builder() {
            match fillable {
                GasOracleFillable::Legacy { gas_limit, gas_price } => {
                    builder.set_gas_limit(gas_limit);
                    builder.set_gas_price(gas_price);
                }
                GasOracleFillable::Eip1559 { gas_limit, estimate } => {
                    builder.set_gas_limit(gas_limit);
                    builder.set_max_fee_per_gas(estimate.max_fee_per_gas);
                    builder.set_max_priority_fee_per_gas(estimate.max_priority_fee_per_gas);
                }
            }
        };
        Ok(tx)
    }
}

pub struct MetricsLayer;

#[derive(Debug, Clone)]
pub struct MetricsService<S> {
    inner: S,
}

// Implement tower::Layer for MetricsLayer.
impl<S> Layer<S> for MetricsLayer {
    type Service = MetricsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MetricsService { inner }
    }
}

/// Implement the [`tower::Service`] trait for the [`MetricsService`].
impl<S> Service<RequestPacket> for MetricsService<S>
where
    S: Service<RequestPacket, Future = TransportFut<'static>, Error = TransportError> + Send + 'static + Clone,
    S::Error: Send + 'static + Debug,
{
    type Error = TransportError;
    type Future = TransportFut<'static>;
    type Response = ResponsePacket;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        // metrics before calling
        let start = Instant::now();

        let method_names = match request.clone() {
            RequestPacket::Single(single_req) => vec![single_req.method().to_owned()],
            RequestPacket::Batch(vec_req) => vec_req.iter().map(|s_req| s_req.method().to_owned()).collect(),
        };

        let future = self.inner.call(request);

        // metrics after calling
        Box::pin(async move {
            let res = future.await;

            let req_duration = start.elapsed();
            method_names.iter().for_each(|method| {
                trace!(method, duration_in_ms = req_duration.as_millis(), "rpc request took");
                #[cfg(all(feature = "telemetry", not(test)))]
                if let Some(metric) = METRIC_RPC_CALLS_TIMING.as_ref() {
                    metric.observe(&[method], req_duration.as_secs_f64());
                }
            });

            // First deserialize the Response object
            match &res {
                Ok(result) => match result {
                    ResponsePacket::Single(a) => match a.payload {
                        ResponsePayload::Success(_) =>
                        {
                            #[cfg(all(feature = "telemetry", not(test)))]
                            if let Some(metric) = METRIC_COUNT_RPC_CALLS.as_ref() {
                                metric.increment(&[&method_names[0], "success"]);
                            }
                        }
                        ResponsePayload::Failure(_) =>
                        {
                            #[cfg(all(feature = "telemetry", not(test)))]
                            if let Some(metric) = METRIC_COUNT_RPC_CALLS.as_ref() {
                                metric.increment(&[&method_names[0], "failure"]);
                            }
                        }
                    },
                    ResponsePacket::Batch(b) => {
                        b.iter().enumerate().for_each(|(i, _)| match b[i].payload {
                            ResponsePayload::Success(_) =>
                            {
                                #[cfg(all(feature = "telemetry", not(test)))]
                                if let Some(metric) = METRIC_COUNT_RPC_CALLS.as_ref() {
                                    metric.increment(&[&method_names[i], "success"]);
                                }
                            }
                            ResponsePayload::Failure(_) =>
                            {
                                #[cfg(all(feature = "telemetry", not(test)))]
                                if let Some(metric) = METRIC_COUNT_RPC_CALLS.as_ref() {
                                    metric.increment(&[&method_names[i], "failure"]);
                                }
                            }
                        });
                    }
                },
                Err(_err) => {
                    // Error details may contain sensitive URL information - avoid logging
                    error!(?method_names, "RPC request failed");
                    method_names.iter().for_each(|_m| {
                        #[cfg(all(feature = "telemetry", not(test)))]
                        if let Some(metric) = METRIC_COUNT_RPC_CALLS.as_ref() {
                            metric.increment(&[_m, "failure"]);
                        }
                    });
                }
            };

            res
        })
    }
}

/// Snapshot of a response cached by the [`SnapshotRequestorLayer`].
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct RequestorResponseSnapshot {
    id: usize,
    request: String,
    response: String,
}

/// Replays an RPC response to a request if it is found in the snapshot YAML file.
/// If no such request has been seen before,
/// it captures the new request/response pair obtained from the inner [`HttpRequestor`]
/// and stores it into the snapshot file.
///
/// This is useful for snapshot testing only and should **NOT** be used in production.
#[derive(Debug, Clone)]
pub struct SnapshotRequestor {
    next_id: Arc<AtomicUsize>,
    entries: Cache<String, RequestorResponseSnapshot>,
    file: String,
    aggressive_save: bool,
    fail_on_miss: bool,
    ignore_snapshot: bool,
}

impl SnapshotRequestor {
    /// Creates a new instance by wrapping an existing [`HttpRequestor`] and capturing
    /// the request/response pairs.
    ///
    /// The constructor does not load any [snapshot entries](SnapshotRequestorLayer) from
    /// the `snapshot_file`.
    /// The [`SnapshotRequestorLayer::load`] method must be used after construction to do that.
    pub fn new(snapshot_file: &str) -> Self {
        Self {
            next_id: Arc::new(AtomicUsize::new(1)),
            entries: Cache::builder().build(),
            file: snapshot_file.to_owned(),
            aggressive_save: false,
            fail_on_miss: false,
            ignore_snapshot: false,
        }
    }

    /// Gets the path to the snapshot disk file.
    pub fn snapshot_path(&self) -> &str {
        &self.file
    }

    /// Clears all entries from the snapshot in memory.
    /// The snapshot file is not changed.
    pub fn clear(&self) {
        self.entries.invalidate_all();
        self.next_id.store(1, Ordering::Relaxed);
    }

    fn snapshot_io_error(action: &'static str, file: &str, error: Error) -> Error {
        Error::new(
            error.kind(),
            SnapshotIoError {
                action,
                file: file.to_string(),
                source: error,
            },
        )
    }

    fn snapshot_serde_error(action: &'static str, file: &str, kind: ErrorKind, error: serde_yaml::Error) -> Error {
        Error::new(
            kind,
            SnapshotSerdeError {
                action,
                file: file.to_string(),
                source: error,
            },
        )
    }

    /// Clears all entries and loads them from the snapshot file.
    /// If `fail_on_miss` is set and the data is successfully loaded, all later
    /// requests that miss the loaded snapshot will result in HTTP error 404.
    pub async fn try_load(&mut self, fail_on_miss: bool) -> Result<(), Error> {
        if self.ignore_snapshot {
            return Ok(());
        }

        let file = File::open(&self.file)
            .map_err(|error| Self::snapshot_io_error("failed to open snapshot file", &self.file, error))?;
        let loaded = serde_yaml::from_reader::<_, Vec<RequestorResponseSnapshot>>(file).map_err(|error| {
            Self::snapshot_serde_error(
                "failed to parse snapshot file",
                &self.file,
                ErrorKind::InvalidData,
                error,
            )
        })?;

        self.clear();

        let loaded_len = futures::stream::iter(loaded)
            .then(|entry| {
                self.next_id.fetch_max(entry.id, Ordering::Relaxed);
                self.entries.insert(entry.request.clone(), entry)
            })
            .collect::<Vec<_>>()
            .await
            .len();

        if loaded_len > 0 {
            self.fail_on_miss = fail_on_miss;
        }

        tracing::debug!(loaded_len, file = %self.file, "snapshot loaded from file");
        Ok(())
    }

    /// Similar as [`SnapshotRequestorLayer::try_load`], except that no entries are cleared if the load fails.
    ///
    /// This method consumes and returns self for easier call chaining.
    pub async fn load(mut self, fail_on_miss: bool) -> Self {
        let _ = self.try_load(fail_on_miss).await;
        self
    }

    /// Forces saving to disk on each newly inserted entry.
    ///
    /// Use this only when the expected number of entries in the snapshot is small.
    pub fn with_aggresive_save(mut self) -> Self {
        self.aggressive_save = true;
        self
    }

    /// If set, the snapshot data will be ignored and resolution
    /// will always be done with the inner requestor.
    ///
    /// This will inhibit any attempts to [`load`](SnapshotRequestorLayer::try_load) or
    /// [`save`](SnapshotRequestorLayer::save) snapshot data.
    pub fn with_ignore_snapshot(mut self, ignore_snapshot: bool) -> Self {
        self.ignore_snapshot = ignore_snapshot;
        self
    }

    /// Save the currently cached entries to the snapshot file on disk.
    ///
    /// Note that this method is automatically called on Drop, so usually it is unnecessary
    /// to call it explicitly.
    pub fn save(&self) -> Result<(), Error> {
        if self.ignore_snapshot {
            return Ok(());
        }

        let mut values: Vec<RequestorResponseSnapshot> = self.entries.iter().map(|(_, r)| r).collect();
        values.sort_unstable_by_key(|a| a.id);

        let file = File::create(&self.file)
            .map_err(|error| Self::snapshot_io_error("failed to create snapshot file", &self.file, error))?;
        let mut writer = BufWriter::new(file);

        serde_yaml::to_writer(&mut writer, &values).map_err(|error| {
            Self::snapshot_serde_error(
                "failed to write snapshot file",
                &self.file,
                ErrorKind::InvalidData,
                error,
            )
        })?;

        writer
            .flush()
            .map_err(|error| Self::snapshot_io_error("failed to flush snapshot file", &self.file, error))?;

        tracing::debug!(entries = values.len(), file = %self.file, "snapshot saved to file");
        Ok(())
    }
}

impl Drop for SnapshotRequestor {
    fn drop(&mut self) {
        if let Err(e) = self.save() {
            tracing::error!(error = %e, "failed to save snapshot");
        }
    }
}

#[derive(Debug, Clone)]
pub struct SnapshotRequestorLayer {
    snapshot_requestor: SnapshotRequestor,
}

impl SnapshotRequestorLayer {
    pub fn new(snapshot_file: &str) -> Self {
        Self {
            snapshot_requestor: SnapshotRequestor::new(snapshot_file),
        }
    }

    pub fn from_requestor(snapshot_requestor: SnapshotRequestor) -> Self {
        Self { snapshot_requestor }
    }
}
#[derive(Debug, Clone)]
pub struct SnapshotRequestorService<S> {
    inner: S,
    snapshot_requestor: SnapshotRequestor,
}

// Implement tower::Layer for MetricsLayer.
impl<S> Layer<S> for SnapshotRequestorLayer {
    type Service = SnapshotRequestorService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        SnapshotRequestorService {
            inner,
            snapshot_requestor: self.snapshot_requestor.clone(),
        }
    }
}

/// Implement the [`tower::Service`] trait for the [`SnapshotRequestorService`].
impl<S> Service<RequestPacket> for SnapshotRequestorService<S>
where
    S: Service<RequestPacket, Future = TransportFut<'static>, Error = TransportError> + Send + 'static + Clone,
    S::Error: Send + 'static + Debug,
{
    type Error = TransportError;
    type Future = TransportFut<'static>;
    type Response = ResponsePacket;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let mut inner = self.inner.clone(); // Clone service
        let snapshot_requestor = self.snapshot_requestor.clone(); // Clone Arc or similar wrapper

        let future = inner.call(request.clone()); // Move request too

        Box::pin(async move {
            let res = future.await;

            let request_string = serde_json::to_string(&request)
                .map_err(|e| TransportErrorKind::Custom(format!("serialize error: {e}").into()))?;

            let inserted = AtomicBool::new(false);

            let _result = snapshot_requestor
                .entries
                .entry(request_string.clone())
                .or_try_insert_with(async {
                    if snapshot_requestor.fail_on_miss {
                        tracing::error!(file = %snapshot_requestor.file, "snapshot entry missing");
                        return Err(TransportErrorKind::http_error(
                            http::StatusCode::NOT_FOUND.into(),
                            "".into(),
                        ));
                    }

                    let response_string = match &res {
                        Ok(result) => match result {
                            ResponsePacket::Single(resp) => match &resp.payload {
                                ResponsePayload::Success(success_payload) => success_payload.to_string(),
                                ResponsePayload::Failure(e) => {
                                    return Err(TransportErrorKind::Custom(format!("RPC error: {e}").into()).into());
                                }
                            },
                            ResponsePacket::Batch(batch) => {
                                let mut responses = Vec::with_capacity(batch.len());
                                for (i, resp) in batch.iter().enumerate() {
                                    match &resp.payload {
                                        ResponsePayload::Success(success_payload) => {
                                            responses.push(success_payload.to_string());
                                        }
                                        ResponsePayload::Failure(e) => {
                                            return Err(TransportErrorKind::Custom(
                                                format!("RPC error in batch item #{i}: {e}").into(),
                                            )
                                            .into());
                                        }
                                    }
                                }
                                responses.join(", ")
                            }
                        },
                        Err(_err) => {
                            // Error details may contain sensitive URL information - avoid logging
                            error!("Error occurred while processing snapshot request");
                            return Err(
                                TransportErrorKind::Custom("Error occurred while processing request".into()).into(),
                            );
                        }
                    };

                    let id = snapshot_requestor.next_id.fetch_add(1, Ordering::SeqCst);
                    inserted.store(true, Ordering::Relaxed);
                    tracing::debug!(id, "saved new snapshot entry");

                    Ok(RequestorResponseSnapshot {
                        id,
                        request: request_string.clone(),
                        response: response_string,
                    })
                })
                .await
                .map(|e| e.into_value().response.into_bytes().into_boxed_slice())
                .map_err(|e| TransportErrorKind::Custom(format!("{e}").into()))?;

            if inserted.load(Ordering::Relaxed) && snapshot_requestor.aggressive_save {
                tracing::debug!("Snapshot entry was NOT found and was resolved");
                snapshot_requestor
                    .save()
                    .map_err(|e| TransportErrorKind::Custom(format!("{e}").into()))?;
            } else {
                tracing::debug!("Snapshot entry was found");
            }

            res
        })
    }
}

pub type AnvilRpcClient = FillProvider<
    JoinFill<
        JoinFill<Identity, JoinFill<GasFiller, JoinFill<BlobGasFiller, JoinFill<NonceFiller, ChainIdFiller>>>>,
        WalletFiller<EthereumWallet>,
    >,
    RootProvider,
>;
/// Used for testing. Creates RPC client to the local Anvil instance.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::expect_used)] // Test-only helper retained as infallible for integration-test fixtures.
pub fn create_rpc_client_to_anvil(
    anvil: &AnvilInstance,
    signer: &hopr_types::crypto::keypairs::ChainKeypair,
) -> Arc<AnvilRpcClient> {
    let wallet = PrivateKeySigner::from_slice(signer.secret().as_ref()).expect("failed to construct wallet");

    let transport_client = ReqwestTransport::new(anvil.endpoint_url());

    let rpc_client = ClientBuilder::default().transport(transport_client.clone(), transport_client.guess_local());

    let provider = ProviderBuilder::new().wallet(wallet).connect_client(rpc_client);

    Arc::new(provider)
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use hopr_bindings::exports::alloy::{
        primitives::U64,
        providers::{Provider, ProviderBuilder},
        rpc::client::{BatchRequest, ClientBuilder},
        transports::{
            HttpError, TransportError, TransportErrorKind,
            http::ReqwestTransport,
            layers::{RetryBackoffLayer, RetryPolicy},
        },
    };
    use serde_json::json;
    use tempfile::{NamedTempFile, tempdir};

    use crate::client::{
        DefaultRetryPolicy, InstrumentedRetryBackoffLayer, MAX_RETRY_AFTER_HINT, RECORDED_RETRIES, SnapshotRequestor,
        ZeroRetryPolicy, compute_retry_queue_delay_secs,
    };

    fn recorded_retries() -> Vec<(String, u32)> {
        RECORDED_RETRIES.with(|recorded| recorded.borrow().clone())
    }

    #[test]
    fn test_compute_retry_queue_delay_secs() {
        // 330 compute units per second allows 16 requests per second.
        assert_eq!(compute_retry_queue_delay_secs(330, 16, 100), 0);
        assert_eq!(compute_retry_queue_delay_secs(330, 17, 100), 1);
        assert_eq!(compute_retry_queue_delay_secs(330, 32, 100), 2);
        // A request near the front of the queue waits less than the queue length suggests.
        assert_eq!(compute_retry_queue_delay_secs(330, 32, 16), 1);
        // A tiny budget never divides by zero.
        assert_eq!(compute_retry_queue_delay_secs(0, 3, 3), 3);
    }

    #[tokio::test]
    async fn test_client_should_fail_on_malformed_response() {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(200)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body("}malformed{")
            .expect(1)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new(2, 1, 1))
            .transport(transport_client.clone(), transport_client.guess_local());

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::DeserError { err: _, text: _ }
        ));
    }

    #[tokio::test]
    async fn test_client_should_retry_on_http_error() {
        let mut server = mockito::Server::new_async().await;

        let too_many_requests: u16 = http::StatusCode::TOO_MANY_REQUESTS.as_u16();

        let m = server
            .mock("POST", "/")
            .with_status(too_many_requests as usize)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body("{}")
            .expect(3)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new(2, 1, 1))
            .transport(transport_client.clone(), transport_client.guess_local());

        // TODO: FIXME: implement a CustomRetryBackoff policy/service and test its `requests_enqueued`
        // let client = JsonRpcProviderClient::new(
        //     &server.url(),
        //     SurfRequestor::default(),
        //     SimpleJsonRpcRetryPolicy {
        //         max_retries: Some(2),
        //         retryable_http_errors: vec![http_types::StatusCode::TooManyRequests],
        //         initial_backoff: Duration::from_millis(100),
        //         ..SimpleJsonRpcRetryPolicy::default()
        //     },
        // );

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::Transport(..)
        ));

        // TODO: Create a customize RetryBackoffService that exposes `requests_enqueued`
        // assert_eq!(
        //     0,
        //     client.requests_enqueued.load(Ordering::SeqCst),
        //     "retry queue should be zero when policy says no more retries"
        // );
    }

    #[tokio::test]
    async fn test_client_should_not_retry_with_zero_retry_policy() {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(404)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body("{}")
            .expect(1)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new_with_policy(2, 1, 1, ZeroRetryPolicy))
            .transport(transport_client.clone(), transport_client.guess_local());

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::Transport(..)
        ));
        // TODO: Create a customize RetryBackoffService that exposes `requests_enqueued`
        // assert_eq!(
        //     0,
        //     client.requests_enqueued.load(Ordering::SeqCst),
        //     "retry queue should be zero when policy says no more retries"
        // );
    }

    #[test]
    fn test_default_retry_policy_retries_gateway_errors_and_retry_after_responses() {
        let policy = DefaultRetryPolicy::default();

        let bad_gateway = TransportErrorKind::http_error(502, String::new());
        assert!(policy.should_retry(&bad_gateway));

        let unavailable_with_retry_after = TransportError::Transport(TransportErrorKind::HttpErrorWithRetryAfter {
            error: HttpError {
                status: 503,
                body: String::new(),
            },
            retry_after: Duration::from_secs(1),
        });
        assert!(policy.should_retry(&unavailable_with_retry_after));

        let not_found = TransportErrorKind::http_error(404, String::new());
        assert!(!policy.should_retry(&not_found));
    }

    #[test]
    fn test_default_retry_policy_honours_retry_after_up_to_its_max_backoff() {
        let policy = DefaultRetryPolicy::default();
        let retry_after = |delay| {
            TransportError::Transport(TransportErrorKind::HttpErrorWithRetryAfter {
                error: HttpError {
                    status: 503,
                    body: String::new(),
                },
                retry_after: delay,
            })
        };

        assert_eq!(
            policy.backoff_hint(&retry_after(Duration::from_secs(2))),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            policy.backoff_hint(&retry_after(Duration::from_secs(60))),
            Some(MAX_RETRY_AFTER_HINT)
        );
        assert_eq!(
            policy.backoff_hint(&TransportErrorKind::http_error(503, String::new())),
            None
        );
    }

    #[tokio::test]
    async fn test_client_should_retry_on_json_rpc_error() {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(200)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body(
                r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "error": {
                "message": "some message",
                "code": -32603
              }
            }"#,
            )
            .expect(3)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let simple_json_rpc_retry_policy = DefaultRetryPolicy {
            initial_backoff: Duration::from_millis(100),
            retryable_json_rpc_errors: vec![-32603],
            ..DefaultRetryPolicy::default()
        };
        let rpc_client = ClientBuilder::default()
            .layer(InstrumentedRetryBackoffLayer::new_with_policy(
                2,
                1,
                1,
                simple_json_rpc_retry_policy,
            ))
            .transport(transport_client.clone(), transport_client.guess_local());

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::Transport(..)
        ));
        // TODO: Create a customize RetryBackoffService that exposes `requests_enqueued`
        // assert_eq!(
        //     0,
        //     client.requests_enqueued.load(Ordering::SeqCst),
        //     "retry queue should be zero when policy says no more retries"
        // );
    }

    #[tokio::test]
    async fn test_client_should_not_retry_on_nonretryable_json_rpc_error() {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(200)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body(
                r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "error": {
                "message": "some message",
                "code": -32000
              }
            }"#,
            )
            .expect(1)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let simple_json_rpc_retry_policy = DefaultRetryPolicy {
            initial_backoff: Duration::from_millis(100),
            retryable_json_rpc_errors: vec![],
            ..DefaultRetryPolicy::default()
        };
        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new_with_policy(
                2,
                1,
                1,
                simple_json_rpc_retry_policy,
            ))
            .transport(transport_client.clone(), transport_client.guess_local());

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::ErrorResp(..)
        ));

        // TODO: Create a customize RetryBackoffService that exposes `requests_enqueued`
        // assert_eq!(
        //     0,
        //     client.requests_enqueued.load(Ordering::SeqCst),
        //     "retry queue should be zero when policy says no more retries"
        // );
    }

    #[tokio::test]
    async fn test_client_should_retry_on_nonretryable_json_rpc_error_if_min_retries_is_given() {
        let mut server = mockito::Server::new_async().await;

        let _m = server
            .mock("POST", "/")
            .with_status(200)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body(
                r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "error": {
                "message": "some message",
                "code": -32000
              }
            }"#,
            )
            .expect(2)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let simple_json_rpc_retry_policy = DefaultRetryPolicy {
            initial_backoff: Duration::from_millis(100),
            retryable_json_rpc_errors: vec![],
            min_retries: Some(1),
            ..DefaultRetryPolicy::default()
        };
        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new_with_policy(
                2,
                1,
                1,
                simple_json_rpc_retry_policy,
            ))
            .transport(transport_client.clone(), transport_client.guess_local());

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        // FIXME: implement minimum retry, and enable the assert
        // m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::ErrorResp(..)
        ));

        // TODO: Create a customize RetryBackoffService that exposes `requests_enqueued`
        // assert_eq!(
        //     0,
        //     client.requests_enqueued.load(Ordering::SeqCst),
        //     "retry queue should be zero when policy says no more retries"
        // );
    }

    #[tokio::test]
    async fn test_client_should_retry_on_malformed_json_rpc_error() {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(200)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "eth_blockNumber"})))
            .with_body(
                r#"{
              "jsonrpc": "2.0",
              "error": {
                "message": "some message",
                "code": -32600
              }
            }"#,
            )
            .expect(3)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url()).unwrap());

        let simple_json_rpc_retry_policy = DefaultRetryPolicy {
            initial_backoff: Duration::from_millis(100),
            retryable_json_rpc_errors: vec![-32600],
            min_retries: Some(1),
            ..DefaultRetryPolicy::default()
        };
        let rpc_client = ClientBuilder::default()
            .layer(RetryBackoffLayer::new_with_policy(
                2,
                1,
                1,
                simple_json_rpc_retry_policy,
            ))
            .transport(transport_client.clone(), transport_client.guess_local());

        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let err = provider
            .raw_request::<(), U64>("eth_blockNumber".into(), ())
            .await
            .expect_err("expected error");

        m.assert();
        assert!(matches!(
            err,
            hopr_bindings::exports::alloy::transports::RpcError::Transport(..)
        ));

        // TODO: Create a customize RetryBackoffService that exposes `requests_enqueued`
        // assert_eq!(
        //     0,
        //     client.requests_enqueued.load(Ordering::SeqCst),
        //     "retry queue should be zero when policy says no more retries"
        // );
    }

    #[tokio::test]
    async fn snapshot_try_load_error_includes_snapshot_path() {
        let snapshot_file = NamedTempFile::new().expect("temp file should be created");
        fs::write(snapshot_file.path(), "not: [valid: yaml").expect("invalid snapshot yaml should be written");

        let path = snapshot_file.path().display().to_string();
        let mut requestor = SnapshotRequestor::new(&path);

        let error = requestor
            .try_load(false)
            .await
            .expect_err("malformed yaml should fail to load");

        let error_text = error.to_string();
        assert!(error_text.contains("failed to parse snapshot file"));
        assert!(error_text.contains(&path));
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn snapshot_try_load_missing_file_preserves_error_kind() {
        let snapshot_dir = tempdir().expect("temp dir should be created");
        let path = snapshot_dir.path().join("missing.yaml").display().to_string();
        let mut requestor = SnapshotRequestor::new(&path);

        let error = requestor
            .try_load(false)
            .await
            .expect_err("missing snapshot file should fail to load");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains(&path));
    }

    #[test]
    fn snapshot_save_error_preserves_error_kind_and_path() {
        let snapshot_dir = tempdir().expect("temp dir should be created");
        let path = snapshot_dir
            .path()
            .join("missing")
            .join("snapshot.yaml")
            .display()
            .to_string();
        let requestor = SnapshotRequestor::new(&path);

        let error = requestor.save().expect_err("saving to a directory path should fail");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        let error_text = error.to_string();
        assert!(error_text.contains("failed to create snapshot file"));
        assert!(error_text.contains(&path));
    }

    #[tokio::test]
    async fn test_single_request_records_its_retries_under_its_method() -> anyhow::Result<()> {
        let mut server = mockito::Server::new_async().await;

        let limited = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32005,"message":"limit exceeded"}}"#)
            .expect(1)
            .create();
        let ok = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":0,"result":"0x7"}"#)
            .expect(1)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url())?);
        let rpc_client = ClientBuilder::default()
            .layer(InstrumentedRetryBackoffLayer::new_with_policy(
                2,
                1,
                100,
                DefaultRetryPolicy::default(),
            ))
            .transport(transport_client.clone(), transport_client.guess_local());
        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let block = provider.raw_request::<(), U64>("eth_blockNumber".into(), ()).await?;

        assert_eq!(block, U64::from(7));
        limited.assert();
        ok.assert();
        assert_eq!(recorded_retries(), vec![("eth_blockNumber".to_owned(), 1)]);

        Ok(())
    }

    #[tokio::test]
    async fn test_batch_should_keep_successful_items_when_another_item_fails() -> anyhow::Result<()> {
        let mut server = mockito::Server::new_async().await;

        // Answer the batch by echoing back the ids the client chose, in reverse order: responses
        // are matched by id, not by position.
        let m = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body_from_request(|request| {
                let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let responses = body
                    .as_array()
                    .expect("a batch request is a JSON array")
                    .iter()
                    .map(|call| match call["method"].as_str() {
                        Some("eth_blockNumber") => json!({"jsonrpc":"2.0","id":call["id"],"result":"0x7"}),
                        _ => json!({"jsonrpc":"2.0","id":call["id"],"error":{"code":-32000,"message":"unavailable"}}),
                    })
                    .rev()
                    .collect::<Vec<_>>();
                serde_json::to_vec(&responses).unwrap()
            })
            // The item error is not retryable, so the batch is sent exactly once.
            .expect(1)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url())?);
        let rpc_client = ClientBuilder::default()
            .layer(InstrumentedRetryBackoffLayer::new_with_policy(
                2,
                1,
                100,
                DefaultRetryPolicy {
                    retryable_json_rpc_errors: vec![],
                    ..DefaultRetryPolicy::default()
                },
            ))
            .transport(transport_client.clone(), transport_client.guess_local());
        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let mut batch = BatchRequest::new(provider.client());
        let succeeding = batch.add_call::<_, U64>("eth_blockNumber", &())?;
        let failing = batch.add_call::<_, U64>("eth_chainId", &())?;

        batch.send().await?;

        assert_eq!(succeeding.await?, U64::from(7));
        assert!(failing.await.is_err(), "the failing item must report its own error");
        m.assert();

        Ok(())
    }

    /// Sends a batch with one successful, one retryable (-32005) and one non-retryable (-32000)
    /// item, with the provider listing the two errors in the given order, and checks that the
    /// packet is returned intact after a single attempt.
    async fn assert_mixed_batch_is_returned_intact(retryable_error_first: bool) -> anyhow::Result<()> {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body_from_request(move |request| {
                let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let calls = body.as_array().expect("a batch request is a JSON array");
                let response_for = |method: &str| {
                    let call = calls
                        .iter()
                        .find(|call| call["method"] == method)
                        .expect("the batch contains every method");
                    match method {
                        "eth_blockNumber" => json!({"jsonrpc":"2.0","id":call["id"],"result":"0x7"}),
                        "eth_chainId" => {
                            json!({"jsonrpc":"2.0","id":call["id"],"error":{"code":-32005,"message":"limit exceeded"}})
                        }
                        _ => json!({"jsonrpc":"2.0","id":call["id"],"error":{"code":-32000,"message":"unavailable"}}),
                    }
                };
                let order = if retryable_error_first {
                    ["eth_chainId", "eth_gasPrice", "eth_blockNumber"]
                } else {
                    ["eth_gasPrice", "eth_chainId", "eth_blockNumber"]
                };
                let responses = order.iter().map(|method| response_for(method)).collect::<Vec<_>>();
                serde_json::to_vec(&responses).unwrap()
            })
            // Part of the batch got an answer, so it is not resent whatever the error order.
            .expect(1)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url())?);
        let rpc_client = ClientBuilder::default()
            .layer(InstrumentedRetryBackoffLayer::new_with_policy(
                2,
                1,
                100,
                DefaultRetryPolicy::default(),
            ))
            .transport(transport_client.clone(), transport_client.guess_local());
        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let mut batch = BatchRequest::new(provider.client());
        let succeeding = batch.add_call::<_, U64>("eth_blockNumber", &())?;
        let retryable = batch.add_call::<_, U64>("eth_chainId", &())?;
        let non_retryable = batch.add_call::<_, U64>("eth_gasPrice", &())?;

        batch.send().await?;

        assert_eq!(succeeding.await?, U64::from(7));
        let retryable_error = retryable
            .await
            .expect_err("the retryable item must report its own error");
        assert_eq!(retryable_error.as_error_resp().map(|error| error.code), Some(-32005));
        let non_retryable_error = non_retryable
            .await
            .expect_err("the non-retryable item must report its own error");
        assert_eq!(
            non_retryable_error.as_error_resp().map(|error| error.code),
            Some(-32000)
        );
        m.assert();
        assert_eq!(recorded_retries(), vec![("batch".to_owned(), 0)]);

        Ok(())
    }

    #[tokio::test]
    async fn test_mixed_batch_with_retryable_error_first_is_returned_intact() -> anyhow::Result<()> {
        assert_mixed_batch_is_returned_intact(true).await
    }

    #[tokio::test]
    async fn test_mixed_batch_with_non_retryable_error_first_is_returned_intact() -> anyhow::Result<()> {
        assert_mixed_batch_is_returned_intact(false).await
    }

    #[tokio::test]
    async fn test_batch_should_be_retried_when_every_item_failed_with_retryable_error() -> anyhow::Result<()> {
        let mut server = mockito::Server::new_async().await;

        let m = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body_from_request(|request| {
                let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let responses = body
                    .as_array()
                    .expect("a batch request is a JSON array")
                    .iter()
                    .map(|call| {
                        json!({"jsonrpc":"2.0","id":call["id"],"error":{"code":-32005,"message":"limit exceeded"}})
                    })
                    .collect::<Vec<_>>();
                serde_json::to_vec(&responses).unwrap()
            })
            // The first attempt plus two retries.
            .expect(3)
            .create();

        let transport_client = ReqwestTransport::new(url::Url::parse(&server.url())?);
        let rpc_client = ClientBuilder::default()
            .layer(InstrumentedRetryBackoffLayer::new_with_policy(
                2,
                1,
                100,
                DefaultRetryPolicy::default(),
            ))
            .transport(transport_client.clone(), transport_client.guess_local());
        let provider = ProviderBuilder::new().connect_client(rpc_client);

        let mut batch = BatchRequest::new(provider.client());
        let first = batch.add_call::<_, U64>("eth_blockNumber", &())?;
        let second = batch.add_call::<_, U64>("eth_chainId", &())?;

        assert!(
            batch.send().await.is_err(),
            "the batch must fail once retries are exhausted"
        );
        assert!(first.await.is_err());
        assert!(second.await.is_err());
        m.assert();
        assert_eq!(recorded_retries(), vec![("batch".to_owned(), 2)]);

        Ok(())
    }
}
