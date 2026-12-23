//! The JSONL output: one `meta` row, one `block` row per block and one `probe` row per probe.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::{fs::File, io::AsyncWriteExt, sync::Mutex};

/// Run parameters, written once at the start.
#[derive(Debug, Clone, Serialize)]
pub struct Meta {
    /// Label of the run, for example the gas configuration used
    pub label: String,
    /// Unix time the run started, in milliseconds
    pub started_unix_ms: u64,
    /// Block time of the chain, in milliseconds
    pub block_time_ms: u64,
    /// Base fee levels visited, in wei
    pub levels_wei: Vec<u64>,
    /// Base fee the run starts from, in wei
    pub floor_wei: u64,
    /// Blocks each level is held on the way up
    pub hold_blocks: u64,
    /// Blocks each level is held on the way down
    pub hold_blocks_down: u64,
    /// Fewest transactions of other users sent per block
    pub traffic_min_per_block: u64,
    /// Most transactions of other users sent per block
    pub traffic_max_per_block: u64,
    /// Blocks spent at the floor, with no probes, before the scenario starts
    pub warmup_blocks: u64,
    /// Chance, in percent, that a ramp block starts a pause of a few blocks
    pub stall_percent: u64,
    /// Speed of the ramps, in percent of the protocol limit
    pub ramp_speed_percent: u64,
    /// Standard deviation of the noise on the base fee, in percent
    pub noise_percent: u64,
    /// Seed of the noise
    pub seed: u64,
    /// Whether probes are sent, with the connector's default fees, when blokli has no estimate
    pub send_without_estimate: bool,
    /// Default `maxFeePerGas` of the connector, in wei
    pub fallback_max_fee_wei: u64,
    /// Default `maxPriorityFeePerGas` of the connector, in wei
    pub fallback_tip_wei: u64,
    /// Probes sent per block
    pub probes_per_block: u64,
    /// Gas limit of a probe
    pub gas_limit: u64,
    /// Fee budget of a transaction in wei, above which a probe is flagged
    pub fee_budget_wei: u64,
}

/// One block of the chain and the decision taken for the next one.
#[derive(Debug, Clone, Serialize)]
pub struct BlockRow {
    /// Milliseconds since the start of the run
    pub t_ms: u64,
    /// Block number
    pub block: u64,
    /// Base fee of the block, in wei
    pub base_fee: u64,
    /// Target of the current segment, in wei
    pub target: u64,
    /// Scenario phase
    pub phase: &'static str,
    /// Index of the current segment
    pub segment: usize,
    /// Base fee set for the next block, in wei
    pub next_base_fee: u64,
    /// Blocks mined since the previous row that the controller did not see
    pub missed_blocks: u64,
    /// `maxFeePerGas` blokli recommended during this block, if it had an estimate
    pub est_max_fee: Option<u64>,
    /// `maxPriorityFeePerGas` blokli recommended during this block, if it had an estimate
    pub est_tip: Option<u64>,
    /// Why the estimate query failed, when it did. A failed query says nothing about whether blokli had an estimate
    pub est_error: Option<String>,
}

/// One probe transaction, written when its outcome is known.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ProbeRow {
    /// Probe number
    pub id: u64,
    /// Milliseconds since the start of the run when it was sent
    pub t_send_ms: u64,
    /// Latest block when it was sent
    pub block_at_send: u64,
    /// Base fee of that block, in wei
    pub base_fee_at_send: u64,
    /// Base fee set for the following block, in wei
    pub next_base_fee: u64,
    /// Target of the scenario segment when it was sent, in wei
    pub target: u64,
    /// Scenario segment when it was sent
    pub segment: usize,
    /// `maxFeePerGas` it was signed with, in wei
    pub max_fee: Option<u64>,
    /// `maxPriorityFeePerGas` it was signed with, in wei
    pub tip: Option<u64>,
    /// Whether a transaction was signed for it. If not, nothing was sent
    pub signed: bool,
    /// `confirmed`, `reverted`, `timeout`, `failed`, `rejected`, `no_estimate`, `pending_at_end` or `error`
    pub outcome: String,
    /// Error code when blokli or the node rejected it
    pub reject_code: Option<String>,
    /// Error message when blokli or the node rejected it
    pub reject_message: Option<String>,
    /// `maxFeePerGas` of the first attempt when the connector corrected the fees and sent again, in wei
    pub first_max_fee: Option<u64>,
    /// `maxPriorityFeePerGas` of the first attempt when the connector corrected the fees and sent again, in wei
    pub first_tip: Option<u64>,
    /// Refusal code of the first attempt when the connector corrected it and sent again
    pub first_reject_code: Option<String>,
    /// What the connector did after a `FEE_TOO_LOW` refusal: `resent with higher fees`, `estimate not higher`
    /// or `estimate query failed`
    pub fee_correction: Option<String>,
    /// What the connector does with the refusal or the timeout: keeps its nonce, consumes it, or re-reads it from the
    /// chain
    pub connector_reaction: Option<String>,
    /// Whether blokli had no estimate and the probe was signed with the connector's default fees
    pub sent_without_estimate: bool,
    /// Last status blokli reported
    pub status: Option<String>,
    /// Why the transaction was not mined, when blokli diagnosed it
    pub unmined_reason: Option<String>,
    /// Transaction hash
    pub tx_hash: Option<String>,
    /// Block it was included in
    pub block_included: Option<u64>,
    /// Milliseconds from sending to first seeing a receipt
    pub included_after_ms: Option<u64>,
    /// Milliseconds from sending to a final status from blokli
    pub final_after_ms: Option<u64>,
    /// Gas used
    pub gas_used: Option<u64>,
    /// Price per gas paid, in wei
    pub effective_gas_price: Option<u64>,
    /// Fee paid, in wei
    pub fee_paid_wei: Option<u64>,
    /// Whether the fee paid is above the fee budget
    pub exceeds_fee_budget: bool,
}

/// Row of the output file.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Row {
    /// Run parameters
    Meta(Meta),
    /// A block
    Block(BlockRow),
    /// A probe
    Probe(Box<ProbeRow>),
    /// Totals at the end of the run
    Summary(Summary),
}

/// Totals at the end of the run.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    /// Probes for which a transaction was signed
    pub probes_sent: u64,
    /// Transactions of other users accepted by the node, signed without blokli
    pub traffic_sent: u64,
    /// Transactions of other users that were refused or not sent
    pub traffic_failed: u64,
    /// Transactions of other users per probe
    pub traffic_per_probe: f64,
}

/// Appends rows to the output file, one JSON object per line.
#[derive(Debug)]
pub struct Output {
    file: Mutex<File>,
}

impl Output {
    /// Create (or truncate) the file at `path`.
    pub async fn create(path: &Path) -> Result<Self> {
        let file = File::create(path)
            .await
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self { file: Mutex::new(file) })
    }

    /// Append one row and flush it, so a partial run can still be read.
    pub async fn write(&self, row: &Row) -> Result<()> {
        let mut line = serde_json::to_vec(row).context("cannot serialize row")?;
        line.push(b'\n');
        let mut file = self.file.lock().await;
        file.write_all(&line).await.context("cannot write row")?;
        file.flush().await.context("cannot flush output")
    }
}
