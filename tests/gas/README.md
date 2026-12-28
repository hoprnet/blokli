# Gas fee soak test

Shows what blokli's fee estimator recommends, and which transactions are included, refused or left pending, while the chain base fee climbs
and falls. It is run by hand and is not part of CI. `just test` runs the unit tests of the harness, but not the soak run.

## What it does

1. Starts the `bloklid-anvil` image with a chosen gas fee policy (`config/api-<name>.toml`) and a fixed block time.
2. Drives the base fee of the node with `anvil_setNextBlockBaseFeePerGas`. On every block the next base fee is set at most 12.5% away from
   the one just mined, as the protocol allows. The run starts at a floor of 20 wei, climbs through the levels, holds each one, and falls
   back to the floor.

   The base fee is not smooth. The scenario follows a clean ramp at `--ramp-speed-percent` of the 12.5% limit (85 by default), and the base
   fee actually set is that ramp times a correlated random factor with a standard deviation of `--noise-percent` (12 by default). Each step
   is still clamped to the protocol limit, so the base fee can fall during a climb and wanders around the level during a hold. The generator
   is seeded (`--seed`), so a run can be repeated. Use `--noise-percent 0 --ramp-speed-percent 100 --stall-percent 0` for the smooth ramp.

   On a ramp the clean trajectory also pauses now and then (`--stall-percent`, 8 by default): with that chance on each ramp block it stops
   for 2 to 6 blocks, and the noise is calmer during the pause, so the base fee stays about flat for a few blocks before the climb resumes.
   With the defaults the climb from 20 wei to 10M wei takes about 160 blocks instead of 111, and the later climbs are longer in the same
   proportion. Before the scenario, the harness waits `--warmup-blocks` (12) blocks at the floor without probes, because blokli's tip
   estimate looks at the last 10 blocks and would otherwise still contain transactions from the image's contract deployment.

3. Sends a probe (a native transfer of 1 wei) through blokli on every block. A probe is signed with the fees from blokli's own `chainInfo`
   estimate and submitted with `sendTransactionAsync`. Each probe uses its own funded account, so a stuck probe never blocks the nonces of
   the next one.
4. Follows every probe until blokli reports a final status, and writes one JSON line per block and per probe.

Default levels: 10 Mwei, 25 Mwei, 50 Mwei, 200 Mwei, 1 gwei, 5 gwei, 10 gwei and 20 gwei, each held for 100 blocks (about 8 minutes at 5 s
per block, 100 s at 1 s). The way down is continuous, with no holds, and the run goes on for 50 more blocks at the floor (`--tail-blocks`).

## Run

Requires Docker and a Rust toolchain (`nix develop`).

```sh
tests/gas/run.sh prod                       # production gas policy, 5 s blocks
tests/gas/run.sh raised                     # same, with the max fee ceiling raised to 50 gwei
BLOCK_TIME_SECS=1 tests/gas/run.sh prod     # faster: 1 s blocks
tests/gas/run.sh prod --levels 10000000,50000000 --hold-blocks 20   # a shorter scenario
```

Holds and ramps are counted in blocks, so a shorter block time shortens the run without changing the scenario. Anvil takes whole seconds. At
5 s per block a full run takes about two hours.

The image is published for amd64 only, so on an arm64 host it runs under emulation. Set `BLOKLI_ANVIL_IMAGE` to use another image.

Run `cargo run -p blokli-gas-soak -- --help` for all options of the driver (levels, floor, hold length, probe cadence, fee budget).

## Traffic from other users

`--traffic-min-per-block` and `--traffic-max-per-block` (default 8 and 11, both 0 turns it off) send transactions of other users of the
chain, an even draw between the two for every block, next to the 2 probes per block (`--probes-per-block`) that go through blokli's
estimate. They are signed without asking blokli: max fee twice the latest base fee plus the tip, from a fresh funded account each. Blokli's
tip estimate is the median of the tips on the chain over the last blocks, so without them the probes are the only source and feed their own
tip back into it, which keeps it up for the whole way down. The tips are drawn from a distribution taken from 1,024 Gnosis Chain blocks
sampled on 2026-12-15 (per-block median of the 10th, 50th and 90th percentile tips: 1 wei, 0.05 gwei, 1.5 gwei); see `src/traffic.rs`. The
amount of traffic per block is a guess, not measured. The run counts both kinds and writes the totals and the number of other transactions
per probe as a `summary` row at the end of the output file; the report shows it in the checks table.

## Mimicking the connector

The probes follow what `hopr-chain-connector` does when it submits a transaction (read in connector 0.38.0 on `main` of
`hoprnet/hopr-impls`, `connector/src/connector/sequencer.rs`, and `hopr-types` 6.0.1 for the defaults; the version hoprd runs may differ):

- It reads `chainInfo` for every transaction and signs with its fees, with the tip clamped to the max fee.
- When a fee is missing from `chainInfo` (blokli has no estimate), it signs with its own defaults from `GasEstimation::default()`: max fee
  10 gwei and tip 2 gwei. `--send-without-estimate` does the same (`--fallback-max-fee-wei` and `--fallback-tip-wei` change the values).
  Without the flag nothing is sent when there is no estimate.
- It signs with a gas limit of 10M (`--gas-limit`), so the balance reserved at submission is gas limit x max fee, 0.1 xDAI at the fallback
  fees. A native transfer uses 21,000 of it.
- After a `FEE_TOO_LOW` refusal it corrects once: it reads the fees again and signs at the same nonce, but only when one of them is higher
  than the refused ones, as blokli caches its estimate for a block. Otherwise the refusal is returned. The report shows the first attempt,
  the corrected fees and the result.
- The nonce corrections for `NONCE_TOO_LOW` and `NONCE_TOO_HIGH` are not exercised: each probe has a fresh account, so its nonce is always
  right.
- After a timeout it never sends the operation again. When blokli diagnosed the nonce as free (`DROPPED` or `NONCE_GAP`) it re-reads the
  nonce from the chain for the next transactions; for `UNDERPRICED`, `QUEUED` and `REPLACED` it keeps it. The report shows this reaction
  next to the diagnosis.
- Any other refusal is returned as is and the nonce is re-read from the chain, except `INSUFFICIENT_FUNDS` (not submitted, nonce kept) and
  `REPLACEMENT_UNDERPRICED`, which means the nonce was consumed.

Not mimicked: the connector signs every transaction of a node with one account, in order, so a transaction that stays pending holds back the
next ones. Each probe here has its own account.

## Gas policy configurations

| File                     | `max_max_fee_per_gas` | Purpose                                                                                |
| ------------------------ | --------------------- | -------------------------------------------------------------------------------------- |
| `config/api-prod.toml`   | 0.05 gwei             | production values                                                                      |
| `config/api-raised.toml` | 50 gwei               | everything else as in production, so the levels above 0.05 gwei can still be estimated |

The entrypoint of the image inserts the file into the `[api]` section when `BLOKLI_API_EXTRA_CONFIG` points to it.

## Output

`results/<timestamp>-<config>-<block time>s.jsonl` has three kinds of rows:

- `meta`: parameters of the run (once).
- `block`: block number, base fee, scenario target and phase, the base fee set for the next block, and the estimate blokli gave during that
  block (`null` when it had none). `est_error` says why when the query failed.
- `probe`: fees it was signed with, base fee when sent, outcome, included block, latency, fee paid, and whether the fee paid is above the
  budget (default 0.0001 xDAI).

Probe outcomes:

| Outcome                       | Meaning                                                                |
| ----------------------------- | ---------------------------------------------------------------------- |
| `confirmed`                   | included and confirmed                                                 |
| `rejected`                    | refused on submission, with the error code (for example `FEE_TOO_LOW`) |
| `timeout`                     | blokli gave up waiting for it to be mined, with its diagnosis          |
| `pending_at_end`              | still pending when the run ended                                       |
| `no_estimate`                 | blokli had no fee estimate, so nothing was sent                        |
| `reverted`, `failed`, `error` | on-chain revert, blokli failure, or harness error                      |

## Report

Open `report.html` in a browser and drop a result file on it, or serve the directory and pass the file in the URL:

```sh
cd tests/gas && python3 -m http.server 8000
# http://localhost:8000/report.html?file=results/<name>.jsonl
```

It shows the base fee, blokli's estimate and every probe on one timeline (log scale), a table by level, and checks on the run itself
(largest base fee step, missed blocks, blocks without an estimate).

## Things to keep in mind

- When the fee ceiling is below the scaled next-block base fee, blokli has no estimate (`chainInfo` fees are `null`). The harness records
  this and sends no probe.
- Anvil refuses a transaction whose max fee is below the current base fee as soon as it is submitted (`FEE_TOO_LOW`). A real node would keep
  it pending. A transaction accepted at a lower base fee and overtaken by a later block stays pending, as it would on a real node.
- Blokli has no field for fee bumps yet, so the output has no column for them.
- The harness has to see each block before the next one is mined. If it misses one, `missed_blocks` is non-zero in the block row and the
  report flags it.
