//! Prometheus metrics for the blokli API server.
//!
//! This module provides metric definitions and update functions for monitoring
//! the health and performance of the blokli service.
//!
//! The following metrics are exported (when the `telemetry` feature is enabled):
//!
//! - `blokli_health`: Gauge (0 or 1) with a `status` label that shows the current health state (`ok`, `timeout`,
//!   `unsynched`, `corrupted`, `verification_failed`).
//! - `blokli_errors_total`: Counter of GraphQL errors, labelled by `type`.
//! - `blokli_request_count`: Counter of GraphQL requests, labelled by `type` (query, mutation, subscription).
//! - `blokli_request_duration_seconds`: Histogram of GraphQL request durations in seconds, labelled by `type`.
//! - `blokli_subscription_connections`: Gauge of currently open subscription SSE connections.
//! - `blokli_subscriptions_active`: Gauge of currently running subscription streams.
//! - `blokli_subscription_events_delivered_total`: Counter of events delivered to subscribers.
//! - `blokli_subscription_event_latency_seconds`: Histogram of the time from publishing an event on the event bus to
//!   writing it to a subscriber.
//! - `blokli_subscription_events_lost_total`: Counter of events lost because a subscriber lagged behind the event bus
//!   (indexer bus and transaction-status bus).

use std::{
    sync::atomic::{AtomicI64, AtomicU64, Ordering},
    time::Instant,
};

#[cfg(test)]
use tokio::sync::Mutex as AsyncMutex;

/// All possible health status label values for `blokli_health`.
pub const HEALTH_STATUS_OK: &str = "ok";
pub const HEALTH_STATUS_TIMEOUT: &str = "timeout";
pub const HEALTH_STATUS_UNSYNCHED: &str = "unsynched";
pub const HEALTH_STATUS_CORRUPTED: &str = "corrupted";
pub const HEALTH_STATUS_VERIFICATION_FAILED: &str = "verification_failed";

/// All possible health status values, used to reset metrics on state transition.
#[cfg(all(feature = "telemetry", not(test)))]
use hopr_types::telemetry as hopr_metrics;
#[cfg(all(feature = "telemetry", not(test)))]
const ALL_HEALTH_STATUSES: &[&str] = &[
    HEALTH_STATUS_OK,
    HEALTH_STATUS_TIMEOUT,
    HEALTH_STATUS_UNSYNCHED,
    HEALTH_STATUS_CORRUPTED,
    HEALTH_STATUS_VERIFICATION_FAILED,
];

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    /// Health status gauge. One label value is set to 1.0, others to 0.0.
    /// `status` label: ok | timeout | unsynched | corrupted | verification_failed
    static ref METRIC_BLOKLI_HEALTH: hopr_metrics::MultiGauge =
        hopr_metrics::MultiGauge::new(
            "blokli_health",
            "Health status of the blokli service (1 = active status, 0 = inactive). \
             Label 'status' indicates current state: ok|timeout|unsynched|corrupted|verification_failed",
            &["status"],
        )
        .unwrap();

    /// Total number of GraphQL errors returned, by error type.
    static ref METRIC_BLOKLI_ERRORS_TOTAL: hopr_metrics::MultiCounter =
        hopr_metrics::MultiCounter::new(
            "blokli_errors_total",
            "Total number of errors returned by the blokli GraphQL API",
            &["type"],
        )
        .unwrap();

    /// Total number of GraphQL requests received, by request type.
    static ref METRIC_BLOKLI_REQUEST_COUNT: hopr_metrics::MultiCounter =
        hopr_metrics::MultiCounter::new(
            "blokli_request_count",
            "Total number of GraphQL requests received by the blokli API",
            &["type"],
        )
        .unwrap();

    /// Histogram of GraphQL request durations in seconds, by request type.
    ///
    /// Note: subscription duration is not tracked here because SSE subscriptions are
    /// long-lived connections whose "duration" is not meaningful as a request metric.
    static ref METRIC_BLOKLI_REQUEST_DURATION_SECONDS: hopr_metrics::MultiHistogram =
        hopr_metrics::MultiHistogram::new(
            "blokli_request_duration_seconds",
            "Duration of GraphQL query and mutation requests handled by the blokli API in seconds",
            vec![0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0],
            &["type"],
        )
        .unwrap();

    /// Number of open subscription SSE connections.
    static ref METRIC_BLOKLI_SUBSCRIPTION_CONNECTIONS: hopr_metrics::SimpleGauge =
        hopr_metrics::SimpleGauge::new(
            "blokli_subscription_connections",
            "Number of currently open subscription SSE connections",
        )
        .unwrap();

    /// Number of running subscription streams.
    static ref METRIC_BLOKLI_SUBSCRIPTIONS_ACTIVE: hopr_metrics::SimpleGauge =
        hopr_metrics::SimpleGauge::new(
            "blokli_subscriptions_active",
            "Number of currently active subscriptions",
        )
        .unwrap();

    /// Total number of events delivered to subscribers.
    static ref METRIC_BLOKLI_SUBSCRIPTION_EVENTS_DELIVERED_TOTAL: hopr_metrics::SimpleCounter =
        hopr_metrics::SimpleCounter::new(
            "blokli_subscription_events_delivered_total",
            "Total number of events delivered to subscribers",
        )
        .unwrap();

    /// Total number of events lost by subscribers that lagged behind the event bus.
    static ref METRIC_BLOKLI_SUBSCRIPTION_EVENTS_LOST_TOTAL: hopr_metrics::SimpleCounter =
        hopr_metrics::SimpleCounter::new(
            "blokli_subscription_events_lost_total",
            "Total number of events lost because a subscriber lagged behind the event bus, including the transaction-status bus",
        )
        .unwrap();

    /// Time from publishing an event on the event bus to handing it to a subscriber's stream.
    static ref METRIC_BLOKLI_SUBSCRIPTION_EVENT_LATENCY_SECONDS: hopr_metrics::SimpleHistogram =
        hopr_metrics::SimpleHistogram::new(
            "blokli_subscription_event_latency_seconds",
            "Time from publishing an event on the event bus to handing it to a subscriber, in seconds",
            vec![0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0],
        )
        .unwrap();
}

/// Plain counters that back the subscription metrics. They are always compiled, so that tests (where the
/// Prometheus registration is disabled) can observe the values.
static OPEN_CONNECTIONS: AtomicI64 = AtomicI64::new(0);
static ACTIVE_SUBSCRIPTIONS: AtomicI64 = AtomicI64::new(0);
static EVENTS_DELIVERED: AtomicU64 = AtomicU64::new(0);
static EVENTS_LOST: AtomicU64 = AtomicU64::new(0);
static EVENT_LATENCY_OBSERVATIONS: AtomicU64 = AtomicU64::new(0);

/// Registers all subscription metrics with Prometheus so that they report a zero sample from startup.
///
/// The metrics are `lazy_static` and would otherwise appear only on first use, so `increase()` and `rate()` would
/// miss the first overflow. Call it once when the API is set up.
pub fn init_subscription_metrics() {
    #[cfg(all(feature = "telemetry", not(test)))]
    {
        lazy_static::initialize(&METRIC_BLOKLI_SUBSCRIPTION_CONNECTIONS);
        lazy_static::initialize(&METRIC_BLOKLI_SUBSCRIPTIONS_ACTIVE);
        lazy_static::initialize(&METRIC_BLOKLI_SUBSCRIPTION_EVENTS_DELIVERED_TOTAL);
        lazy_static::initialize(&METRIC_BLOKLI_SUBSCRIPTION_EVENTS_LOST_TOTAL);
        lazy_static::initialize(&METRIC_BLOKLI_SUBSCRIPTION_EVENT_LATENCY_SECONDS);
    }
}

/// Keeps `blokli_subscription_connections` incremented while it is alive.
///
/// The gauge is decremented on drop, so cancellation and client disconnects are covered.
#[derive(Debug)]
pub struct ConnectionGuard(());

impl ConnectionGuard {
    /// Registers one open SSE connection.
    pub fn new() -> Self {
        OPEN_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_BLOKLI_SUBSCRIPTION_CONNECTIONS.increment(1.0);
        Self(())
    }
}

impl Default for ConnectionGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        OPEN_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_BLOKLI_SUBSCRIPTION_CONNECTIONS.decrement(1.0);
    }
}

/// Keeps `blokli_subscriptions_active` incremented while it is alive.
///
/// The gauge is decremented on drop, so cancellation and client disconnects are covered.
#[derive(Debug)]
pub struct SubscriptionGuard(());

impl SubscriptionGuard {
    /// Registers one running subscription.
    pub fn new() -> Self {
        ACTIVE_SUBSCRIPTIONS.fetch_add(1, Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_BLOKLI_SUBSCRIPTIONS_ACTIVE.increment(1.0);
        Self(())
    }
}

impl Default for SubscriptionGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        ACTIVE_SUBSCRIPTIONS.fetch_sub(1, Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_BLOKLI_SUBSCRIPTIONS_ACTIVE.decrement(1.0);
    }
}

/// Increment the `blokli_subscription_events_delivered_total` counter by one.
pub fn increment_events_delivered() {
    EVENTS_DELIVERED.fetch_add(1, Ordering::Relaxed);
    #[cfg(all(feature = "telemetry", not(test)))]
    METRIC_BLOKLI_SUBSCRIPTION_EVENTS_DELIVERED_TOTAL.increment();
}

/// Add `count` to the `blokli_subscription_events_lost_total` counter.
#[allow(unused_variables)]
pub fn add_events_lost(count: u64) {
    EVENTS_LOST.fetch_add(count, Ordering::Relaxed);
    #[cfg(all(feature = "telemetry", not(test)))]
    METRIC_BLOKLI_SUBSCRIPTION_EVENTS_LOST_TOTAL.increment_by(count);
}

/// Record how long an event took from publication on the event bus to being handed to a subscriber.
///
/// `published_at` is the publish time carried by the bus entry; nothing is recorded when it is absent.
pub fn observe_emit_latency(published_at: Option<Instant>) {
    let Some(_published_at) = published_at else {
        return;
    };
    EVENT_LATENCY_OBSERVATIONS.fetch_add(1, Ordering::Relaxed);
    #[cfg(all(feature = "telemetry", not(test)))]
    METRIC_BLOKLI_SUBSCRIPTION_EVENT_LATENCY_SECONDS.observe(_published_at.elapsed().as_secs_f64());
}

/// Number of event latencies recorded since start.
pub fn emit_latency_observations() -> u64 {
    EVENT_LATENCY_OBSERVATIONS.load(Ordering::Relaxed)
}

/// Number of currently open subscription SSE connections.
pub fn open_connections() -> i64 {
    OPEN_CONNECTIONS.load(Ordering::Relaxed)
}

/// Number of currently running subscriptions.
pub fn active_subscriptions() -> i64 {
    ACTIVE_SUBSCRIPTIONS.load(Ordering::Relaxed)
}

/// Total number of events delivered to subscribers since start.
pub fn events_delivered() -> u64 {
    EVENTS_DELIVERED.load(Ordering::Relaxed)
}

/// Total number of events lost to lagging subscribers since start.
pub fn events_lost() -> u64 {
    EVENTS_LOST.load(Ordering::Relaxed)
}

/// Update the `blokli_health` gauge to reflect a new health status.
///
/// Sets the gauge for `active_status` to 1.0 and all other status labels to 0.0,
/// so that exactly one label value is active at any time.
#[allow(unused_variables)]
pub fn set_health_status(active_status: &str) {
    #[cfg(all(feature = "telemetry", not(test)))]
    {
        for status in ALL_HEALTH_STATUSES {
            let value = if *status == active_status { 1.0 } else { 0.0 };
            METRIC_BLOKLI_HEALTH.set(&[status], value);
        }
    }
}

/// Increment the `blokli_errors_total` counter for the given error type.
#[allow(unused_variables)]
pub fn increment_errors(error_type: &str) {
    #[cfg(all(feature = "telemetry", not(test)))]
    METRIC_BLOKLI_ERRORS_TOTAL.increment(&[error_type]);
}

/// Increment the `blokli_request_count` counter for the given request type.
#[allow(unused_variables)]
pub fn increment_request_count(request_type: &str) {
    #[cfg(all(feature = "telemetry", not(test)))]
    METRIC_BLOKLI_REQUEST_COUNT.increment(&[request_type]);
}

/// Record a request duration for the `blokli_request_duration_seconds` histogram.
///
/// Only call this for queries and mutations. Subscriptions are long-lived SSE connections
/// and their setup time is tracked separately via `blokli_request_count`.
#[allow(unused_variables)]
pub fn observe_request_duration(request_type: &str, duration_secs: f64) {
    #[cfg(all(feature = "telemetry", not(test)))]
    METRIC_BLOKLI_REQUEST_DURATION_SECONDS.observe(&[request_type], duration_secs);
}

/// The subscription gauges are process-wide, so tests that assert on them hold this lock.
#[cfg(test)]
pub(crate) static GAUGE_TEST_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_subscription_metrics_does_not_change_values() {
        let _lock = GAUGE_TEST_LOCK.blocking_lock();
        let (connections, delivered, lost) = (open_connections(), events_delivered(), events_lost());

        init_subscription_metrics();
        init_subscription_metrics();

        assert_eq!(open_connections(), connections);
        assert_eq!(events_delivered(), delivered);
        assert_eq!(events_lost(), lost);
    }

    #[test]
    fn concurrent_guards_end_at_zero() {
        let _lock = GAUGE_TEST_LOCK.blocking_lock();
        let connections_before = open_connections();
        let active_before = active_subscriptions();

        let handles: Vec<_> = (0..16)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..1000 {
                        let _connection = ConnectionGuard::new();
                        let _subscription = SubscriptionGuard::new();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("guard thread must not panic");
        }

        assert_eq!(open_connections(), connections_before);
        assert_eq!(active_subscriptions(), active_before);
    }
}
