# Blokli RPC Retries High

- Rule name: `blokli-rpc-retries-high`
- Severity: Warning
- Responsible: DevOps Engineer

This alert fires when the p95 of `blokli_retries_per_rpc_call` (a histogram with integer buckets 0-10, recorded in
`chain/rpc/src/client.rs`) exceeds `monitoring.prometheusRule.rules.rpcRetriesHigh.thresholdRetries` (default 3 retries), sustained for over
`monitoring.prometheusRule.rules.rpcRetriesHigh.for` (default 10m).

This is an earlier warning signal than [Blokli RPC Failure Rate High](blokli-rpc-failure-rate-high.md): calls that eventually succeed after
several retries do not count as `result="failure"`, but a rising retry count still indicates the RPC provider is flaky or being
rate-limited, and is a leading indicator of an incoming failure-rate or latency spike.

**How the metric is recorded**: `InstrumentedRetryBackoffLayer` (`chain/rpc/src/client.rs`, wired only in `chain/api/src/lib.rs`; the
standalone `api` client still uses alloy's layer) observes `blokli_retries_per_rpc_call` once per packet: a single request is labelled by
its method, a batch is one observation labelled `batch` with the retry count of the batch as a whole. A mixed batch (any item succeeded or
failed with a non-retryable error) is returned intact after one attempt and never contributes retries. The layer allows at most 2 retries
per request (`chain/api/src/lib.rs`), so observed values are 0..2 and, since the alert uses a strict `>`, the p95 cannot exceed the default
`thresholdRetries` of 3: set it to 1 for the alert to be able to fire.

**Backoff**: retries use the policy's exponential backoff: retry `n` waits `initial_backoff * (1 + backoff_coefficient)^(n - 1)`, capped at
`max_backoff`. `min_retries` can retry an error the policy would otherwise reject, and `backoff_on_transport_errors` controls whether errors
that leave no usable response grow or stay at `initial_backoff`. This does not affect the metric, which counts retries in the layer itself.

## Impact

No immediate user-facing impact if retries are still succeeding, but indexing throughput is degraded and the provider is close to tipping
into outright failures.

## Diagnosis

- Break down retries by RPC method:
  - `histogram_quantile(0.95, sum by (le, call) (rate(blokli_retries_per_rpc_call_bucket[5m])))`
- Check `config.maxRpcRequestsPerSec` — retries often correlate with the provider rate-limiting Blokli; lowering this value can reduce retry
  pressure.
- Check [Tenderly's status page](https://tenderly.co/status) for known rate-limit or capacity issues.
- Cross-check with [Blokli RPC Failure Rate High](blokli-rpc-failure-rate-high.md) and
  [Blokli RPC Call Latency High](blokli-rpc-call-latency-high.md) — retries frequently precede or accompany both.
- If retries are consistently high for a specific method, check whether request parameters (e.g. block range size) can be reduced to fit
  within the provider's limits.
