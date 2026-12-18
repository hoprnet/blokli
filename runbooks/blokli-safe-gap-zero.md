# Blokli Safe Gap Zero

- Rule name: `blokli-safe-gap-zero`
- Severity: Warning
- Responsible: DevOps Engineer

This alert fires when `blokli_safe_gap_blocks` stays at `0` for over `monitoring.prometheusRule.rules.safeGapZero.for` (default 10m). The
gauge holds the distance from the latest block to the `safe` block. On Gnosis Chain the `safe` block is normally a few blocks behind the
latest block, so a sustained zero means that the RPC endpoint serves the `safe` tag as `latest`. The gauge is unset while the endpoint does
not report `safe`, so missing data does not fire the alert.

The gauge does not carry the confirmation mode. The alert also matches in `depth` mode, where a zero gap has no effect on confirmations.

## Impact

In the `safe_or_depth` and `safe` modes the indexer treats the `safe` block as confirmed. With a zero gap, the confirmed block equals the
latest block and the indexer runs with no confirmations. A reorganization can then remove data that the indexer already stored. See
[Fast Confirmation](fast-confirmation.md).

## Diagnosis

- Check `indexer.confirmation.mode` in the configuration. If the mode is `depth`, the alert has no effect and can be ignored.
- Check `blokli_safe_gap_blocks` over a longer period to see whether the gap is always `0` or only drops to `0` for a while.
- Query the configured RPC endpoint for the `safe` and `latest` blocks and compare the numbers:
  - `cast block safe --rpc-url <url> -f number` and `cast block latest --rpc-url <url> -f number`
- Check whether the endpoint sits behind a provider or proxy that maps the `safe` tag to `latest`.
- Compare with a second endpoint or a different provider.

## Resolution

- Switch to an RPC endpoint that reports a real `safe` block.
- Until then, set `indexer.confirmation.mode` to `depth` and restart the daemon, so that the confirmation depth applies.
