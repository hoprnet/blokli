//! Gas fee soak test: drives the base fee of an anvil node through a ramp and sends probe transactions through
//! blokli, recording what its fee estimator recommends and what happens to each transaction.
//!
//! See `tests/gas/README.md`.

mod blokli;
mod output;
mod probe;
mod rpc;
mod schedule;
mod traffic;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use clap::Parser;
use tokio::{sync::watch, time};

use crate::{
    blokli::{Blokli, Fees},
    output::{BlockRow, Meta, Output, Row, Summary},
    probe::{ChainView, ProbeContext, elapsed_ms},
    rpc::Rpc,
    schedule::{Noise, Phase, Scenario, Stalls, Step, build_segments},
};

/// Drive the base fee of an anvil node through a ramp and record how blokli handles transactions.
#[derive(Debug, Parser)]
struct Args {
    /// JSON-RPC endpoint of the anvil node
    #[arg(long, default_value = "http://127.0.0.1:8545")]
    rpc_url: String,
    /// GraphQL endpoint of blokli
    #[arg(long, default_value = "http://127.0.0.1:8080/graphql")]
    blokli_url: String,
    /// JSONL file to write
    #[arg(long)]
    output: PathBuf,
    /// Label of the run, for example the gas configuration used
    #[arg(long, default_value = "run")]
    label: String,
    /// Block time of the chain in milliseconds, as set on anvil
    #[arg(long, default_value_t = 5_000)]
    block_time_ms: u64,
    /// Base fee levels to visit in wei, ascending
    #[arg(
        long,
        value_delimiter = ',',
        default_values_t = [10_000_000u64, 25_000_000, 50_000_000, 200_000_000, 1_000_000_000, 5_000_000_000, 10_000_000_000, 20_000_000_000]
    )]
    levels: Vec<u64>,
    /// Base fee the run starts and ends at, in wei, at least 8
    #[arg(long, default_value_t = 20)]
    floor: u64,
    /// Blocks to hold each level on the way up (100 blocks are 100 s at 1 s per block)
    #[arg(long, default_value_t = 100)]
    hold_blocks: u64,
    /// Blocks to hold each level on the way down
    #[arg(long, default_value_t = 0)]
    hold_blocks_down: u64,
    /// Fewest transactions of other users sent per block, signed without asking blokli for fees. They set the tip
    /// history of the chain, which the probes alone would otherwise feed back into. Both limits zero sends none
    #[arg(long, default_value_t = 8)]
    traffic_min_per_block: u64,
    /// Most transactions of other users sent per block
    #[arg(long, default_value_t = 11)]
    traffic_max_per_block: u64,
    /// Blocks to keep going at the floor once the way down is done
    #[arg(long, default_value_t = 50)]
    tail_blocks: u64,
    /// Blocks to wait at the floor, with no probes, before the scenario starts. Blokli's tip estimate looks at the
    /// last 10 blocks, so this must be above 10 for transactions sent before the run to drop out of it
    #[arg(long, default_value_t = 12)]
    warmup_blocks: u64,
    /// When blokli has no estimate, sign with the connector's default fees and send anyway, as the connector does
    #[arg(long)]
    send_without_estimate: bool,
    /// `maxFeePerGas` the connector falls back to (`GasEstimation::default()` in `hopr-types`: 10 gwei)
    #[arg(long, default_value_t = 10_000_000_000)]
    fallback_max_fee_wei: u64,
    /// `maxPriorityFeePerGas` the connector falls back to (`GasEstimation::default()` in `hopr-types`: 2 gwei)
    #[arg(long, default_value_t = 2_000_000_000)]
    fallback_tip_wei: u64,
    /// Speed of the ramps between levels, in percent of the 12.5% per block limit. Below 100 the noise can make the
    /// base fee fall during a climb
    #[arg(long, default_value_t = 85)]
    ramp_speed_percent: u64,
    /// Chance, in percent, that a block of a ramp starts a pause of 2 to 6 blocks during which the base fee stays
    /// about flat. 0 for ramps without pauses
    #[arg(long, default_value_t = 8)]
    stall_percent: u64,
    /// Noise on the base fee, as a standard deviation in percent around the clean ramp. The change between two blocks
    /// stays within the 12.5% limit. 0 gives a smooth ramp
    #[arg(long, default_value_t = 12)]
    noise_percent: u64,
    /// Seed of the noise, to repeat a run
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Probes sent per block, through blokli's fee estimate
    #[arg(long, default_value_t = 2)]
    probes_per_block: u64,
    /// How often to poll the chain for a new block, in milliseconds
    #[arg(long, default_value_t = 100)]
    poll_ms: u64,
    /// Gas limit of a probe. The connector signs with 10M (`GasEstimation::default()` in `hopr-types`), which sets the
    /// balance reserved at submission. A native transfer uses 21,000 of it
    #[arg(long, default_value_t = 10_000_000)]
    gas_limit: u64,
    /// Chain id of the node
    #[arg(long, default_value_t = 31_337)]
    chain_id: u64,
    /// Fee, in wei, above which a probe is flagged (0.0001 xDAI)
    #[arg(long, default_value_t = 100_000_000_000_000)]
    fee_budget_wei: u64,
    /// Seconds probes still in flight get to conclude after the scenario ends
    #[arg(long, default_value_t = 90)]
    drain_secs: u64,
    /// Seconds to wait for anvil and blokli to be ready
    #[arg(long, default_value_t = 600)]
    ready_timeout_secs: u64,
}

impl Args {
    fn validate(&self) -> Result<()> {
        if self.levels.is_empty() {
            bail!("at least one level is required");
        }
        if self.levels.windows(2).any(|pair| pair[0] >= pair[1]) {
            bail!("levels must be strictly ascending");
        }
        if self.levels.first().is_some_and(|&first| first <= self.floor) {
            bail!("the first level must be above the floor");
        }
        // Below 8 wei the 12.5% step down rounds to zero, so the way down would never reach the floor.
        if self.floor < 8 {
            bail!("the floor must be at least 8 wei");
        }
        if self.ramp_speed_percent == 0 || self.ramp_speed_percent > 100 {
            bail!("ramp-speed-percent must be between 1 and 100");
        }
        if self.stall_percent > 50 {
            bail!("stall-percent must be at most 50");
        }
        if self.noise_percent > 40 {
            bail!("noise-percent must be at most 40");
        }
        if self.probes_per_block == 0 {
            bail!("probes-per-block must be at least 1");
        }
        if self.traffic_min_per_block > self.traffic_max_per_block {
            bail!("traffic-min-per-block must not exceed traffic-max-per-block");
        }
        Ok(())
    }
}

/// Probes by outcome, without those for which nothing was signed or sent for lack of an estimate.
fn count_sent(outcomes: &BTreeMap<String, u64>) -> u64 {
    outcomes
        .iter()
        .filter(|(outcome, _)| outcome.as_str() != "no_estimate")
        .map(|(_, count)| count)
        .sum()
}

/// `part` per `whole`, zero when there is no `whole`.
#[allow(clippy::cast_precision_loss)]
fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 / whole as f64 }
}

async fn wait_until_ready(rpc: &Rpc, blokli: &Blokli, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if rpc.latest_block().await.is_ok() && blokli.is_ready().await {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("anvil and blokli were not ready within {} s", timeout.as_secs());
        }
        time::sleep(Duration::from_secs(2)).await;
    }
}

/// The estimate of a block row and, when the query failed, why.
fn estimate_columns(result: Result<Option<Fees>>) -> (Option<Fees>, Option<String>) {
    match result {
        Ok(estimate) => (estimate, None),
        Err(error) => (None, Some(format!("{error:#}"))),
    }
}

/// Follow the chain and set the next base fee on every block until the scenario is over.
async fn drive_base_fee(
    args: &Args,
    rpc: &Rpc,
    blokli: &Blokli,
    out: &Output,
    start: Instant,
    views: watch::Sender<Option<ChainView>>,
) -> Result<()> {
    let mut scenario = Scenario::new(
        build_segments(
            &args.levels,
            args.floor,
            args.hold_blocks,
            args.hold_blocks_down,
            args.tail_blocks,
        ),
        args.ramp_speed_percent,
    );
    let mut last_block: Option<u64> = None;
    let mut last_segment: Option<usize> = None;
    let mut first_block = true;
    let mut warmup_left = args.warmup_blocks;
    let mut noise = Noise::new(args.seed, args.noise_percent);
    // The trajectory the scenario follows. The base fee set on the chain is this one with noise on top.
    let mut clean = args.floor;
    let mut stalls = Stalls::new(args.seed, args.stall_percent);
    let mut last_step: Option<Step> = None;
    let poll = Duration::from_millis(args.poll_ms);

    loop {
        let block = rpc.latest_block().await?;
        if last_block == Some(block.number) {
            time::sleep(poll).await;
            continue;
        }
        let missed_blocks = last_block.map_or(0, |last| block.number.saturating_sub(last + 1));
        last_block = Some(block.number);

        let (next_base_fee, target, phase, segment) = if first_block {
            // Jump to the floor: the only step not bounded by the protocol limit.
            first_block = false;
            (args.floor, args.floor, Phase::Reset, 0)
        } else if warmup_left > 0 {
            warmup_left -= 1;
            (args.floor, args.floor, Phase::Warmup, 0)
        } else {
            // On a ramp the clean trajectory sometimes pauses for a few blocks.
            let ramping = last_step.is_some_and(|step| matches!(step.phase, Phase::Up | Phase::Down));
            let paused = ramping && stalls.pause();
            let step = match last_step {
                Some(previous) if paused => Step {
                    next_base_fee: clean,
                    ..previous
                },
                _ => match scenario.step(clean) {
                    Some(step) => step,
                    None => return Ok(()),
                },
            };
            clean = step.next_base_fee;
            last_step = Some(step);
            let noisy = noise.apply(block.base_fee, clean, paused);
            (noisy, step.target, step.phase, step.segment)
        };
        rpc.set_next_base_fee(next_base_fee).await?;
        if !matches!(phase, Phase::Reset | Phase::Warmup) {
            let _ = views.send(Some(ChainView {
                block: block.number,
                base_fee: block.base_fee,
                next_base_fee,
                target,
                segment,
            }));
        }
        if !matches!(phase, Phase::Reset | Phase::Warmup) && last_segment != Some(segment) {
            last_segment = Some(segment);
            eprintln!(
                "t={:>6}s block {} base fee {} wei: segment {} ({}) towards {} wei",
                elapsed_ms(start) / 1000,
                block.number,
                block.base_fee,
                segment,
                phase.as_str(),
                target
            );
        }

        let (estimate, est_error) = estimate_columns(blokli.recommended_fees().await);
        out.write(&Row::Block(BlockRow {
            t_ms: elapsed_ms(start),
            block: block.number,
            base_fee: block.base_fee,
            target,
            phase: phase.as_str(),
            segment,
            next_base_fee,
            missed_blocks,
            est_max_fee: estimate.map(|fees| fees.max_fee_per_gas),
            est_tip: estimate.map(|fees| fees.max_priority_fee_per_gas),
            est_error,
        }))
        .await?;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    args.validate()?;

    let rpc = Rpc::new(&args.rpc_url);
    let blokli = Blokli::new(&args.blokli_url);
    eprintln!("waiting for anvil and blokli");
    wait_until_ready(&rpc, &blokli, Duration::from_secs(args.ready_timeout_secs)).await?;

    let out = Arc::new(Output::create(&args.output).await?);
    out.write(&Row::Meta(Meta {
        label: args.label.clone(),
        started_unix_ms: u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis()).unwrap_or(0),
        block_time_ms: args.block_time_ms,
        levels_wei: args.levels.clone(),
        floor_wei: args.floor,
        hold_blocks: args.hold_blocks,
        hold_blocks_down: args.hold_blocks_down,
        traffic_min_per_block: args.traffic_min_per_block,
        traffic_max_per_block: args.traffic_max_per_block,
        warmup_blocks: args.warmup_blocks,
        stall_percent: args.stall_percent,
        ramp_speed_percent: args.ramp_speed_percent,
        noise_percent: args.noise_percent,
        seed: args.seed,
        send_without_estimate: args.send_without_estimate,
        fallback_max_fee_wei: args.fallback_max_fee_wei,
        fallback_tip_wei: args.fallback_tip_wei,
        probes_per_block: args.probes_per_block,
        gas_limit: args.gas_limit,
        fee_budget_wei: args.fee_budget_wei,
    }))
    .await?;

    let start = Instant::now();
    let (views_tx, views_rx) = watch::channel(None);
    let probes = tokio::spawn(probe::run(
        Arc::new(ProbeContext {
            rpc: rpc.clone(),
            blokli: blokli.clone(),
            out: out.clone(),
            start,
            chain_id: args.chain_id,
            gas_limit: args.gas_limit,
            fee_budget_wei: args.fee_budget_wei,
            per_block: args.probes_per_block,
            drain: Duration::from_secs(args.drain_secs),
            poll: Duration::from_secs(1),
            fallback: args.send_without_estimate.then_some(Fees {
                max_fee_per_gas: args.fallback_max_fee_wei,
                max_priority_fee_per_gas: args.fallback_tip_wei,
            }),
        }),
        views_rx,
    ));

    let traffic_counts = Arc::new(traffic::Counts::default());
    let traffic = (args.traffic_max_per_block > 0).then(|| {
        tokio::spawn(traffic::run(
            rpc.clone(),
            args.chain_id,
            args.traffic_min_per_block,
            args.traffic_max_per_block,
            args.seed,
            Duration::from_millis(args.poll_ms),
            traffic_counts.clone(),
        ))
    });

    eprintln!("running, writing {}", args.output.display());
    let scenario = tokio::select! {
        result = drive_base_fee(&args, &rpc, &blokli, &out, start, views_tx) => result,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("interrupted, letting probes in flight conclude");
            Ok(())
        }
    };

    // Dropping the sender (moved into the select above) ends the probe loop, which then drains.
    let outcomes = probes.await?;
    if let Some(traffic) = traffic {
        traffic.abort();
    }
    eprintln!("probes by outcome: {outcomes:?}");
    let probes_sent = count_sent(&outcomes);
    let traffic_sent = traffic_counts.sent.load(Ordering::Relaxed);
    let summary = Summary {
        probes_sent,
        traffic_sent,
        traffic_failed: traffic_counts.failed.load(Ordering::Relaxed),
        traffic_per_probe: ratio(traffic_sent, probes_sent),
    };
    eprintln!(
        "transactions: {} through blokli's estimate, {} outside it ({:.2} per probe), {} of those failed",
        summary.probes_sent, summary.traffic_sent, summary.traffic_per_probe, summary.traffic_failed
    );
    out.write(&Row::Summary(summary)).await?;
    scenario
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use anyhow::anyhow;
    use clap::Parser;

    use super::{Args, count_sent, estimate_columns, ratio};

    #[test]
    fn probes_without_an_estimate_are_not_counted_as_sent() {
        let outcomes = BTreeMap::from([
            ("confirmed".to_string(), 3),
            ("rejected".to_string(), 2),
            ("no_estimate".to_string(), 4),
        ]);
        assert_eq!(count_sent(&outcomes), 5);
    }

    #[test]
    fn a_floor_below_8_wei_is_refused() {
        let validate = |floor: &str| {
            Args::try_parse_from(["gas-soak", "--output", "run.jsonl", "--floor", floor])
                .expect("arguments")
                .validate()
        };
        let error = validate("7").expect_err("floor of 7 wei");
        assert_eq!(error.to_string(), "the floor must be at least 8 wei");
        assert!(validate("8").is_ok());
    }

    #[test]
    fn a_failed_estimate_query_is_recorded_with_its_reason() {
        assert_eq!(estimate_columns(Ok(None)), (None, None));
        assert_eq!(
            estimate_columns(Err(anyhow!("chainInfo failed"))),
            (None, Some("chainInfo failed".to_string()))
        );
    }

    #[test]
    fn ratio_is_the_part_per_whole_and_zero_without_a_whole() {
        assert!((ratio(9, 2) - 4.5).abs() < f64::EPSILON);
        assert!(ratio(5, 0).abs() < f64::EPSILON);
    }
}
