//! Probe transactions: signed with blokli's fee estimate, submitted through blokli, followed until they conclude.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use hopr_bindings::exports::alloy::{
    consensus::{SignableTransaction, TxEip1559},
    eips::eip2718::Encodable2718,
    primitives::{Address, B256, Bytes, TxKind, U256},
    signers::{SignerSync, local::PrivateKeySigner},
};
use tokio::{sync::watch, task::JoinSet, time};

use crate::{
    blokli::{Blokli, Fees, SendOutcome},
    output::{Output, ProbeRow, Row},
    rpc::Rpc,
};

/// Balance given to the account of each probe, in wei (1 xDAI).
const FUNDING_WEI: u128 = 1_000_000_000_000_000_000;

/// What the controller knows about the chain when a block is observed.
#[derive(Debug, Clone, Copy)]
pub struct ChainView {
    /// Block number
    pub block: u64,
    /// Base fee of the block, in wei
    pub base_fee: u64,
    /// Base fee set for the next block, in wei
    pub next_base_fee: u64,
    /// Target of the current segment, in wei
    pub target: u64,
    /// Index of the current segment
    pub segment: usize,
}

/// Everything a probe needs.
#[derive(Debug)]
pub struct ProbeContext {
    /// The anvil node
    pub rpc: Rpc,
    /// Blokli
    pub blokli: Blokli,
    /// Output file
    pub out: Arc<Output>,
    /// Start of the run
    pub start: Instant,
    /// Chain id to sign for
    pub chain_id: u64,
    /// Gas limit of a probe
    pub gas_limit: u64,
    /// Fee above which a probe is flagged, in wei
    pub fee_budget_wei: u64,
    /// A probe is sent every this many blocks
    pub every_blocks: u64,
    /// Time probes still in flight get to conclude once the scenario is over
    pub drain: Duration,
    /// Interval between status checks of a probe
    pub poll: Duration,
    /// What the connector signs with when blokli has no estimate. `None` sends nothing in that case
    pub fallback: Option<Fees>,
}

impl ProbeContext {
    /// Milliseconds since the start of the run.
    pub fn elapsed_ms(&self) -> u64 {
        elapsed_ms(self.start)
    }
}

/// Milliseconds since `since`.
pub fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Send a probe on every `every_blocks`-th block until the scenario ends, then let the probes conclude.
///
/// Returns how many probes ended with each outcome.
pub async fn run(ctx: Arc<ProbeContext>, mut views: watch::Receiver<Option<ChainView>>) -> BTreeMap<String, u64> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks: JoinSet<String> = JoinSet::new();
    let mut next_id: u64 = 0;
    let mut outcomes: BTreeMap<String, u64> = BTreeMap::new();

    while views.changed().await.is_ok() {
        let Some(view) = *views.borrow_and_update() else {
            continue;
        };
        if view.block % ctx.every_blocks != 0 {
            continue;
        }
        tasks.spawn(probe(ctx.clone(), next_id, view, stop_rx.clone()));
        next_id += 1;
    }

    let drained = time::timeout(ctx.drain, collect(&mut tasks, &mut outcomes)).await;
    if drained.is_err() {
        // Probes still in flight are reported as pending.
        let _ = stop_tx.send(true);
        collect(&mut tasks, &mut outcomes).await;
    }
    outcomes
}

async fn collect(tasks: &mut JoinSet<String>, outcomes: &mut BTreeMap<String, u64>) {
    while let Some(joined) = tasks.join_next().await {
        let outcome = joined.unwrap_or_else(|_| "error".to_string());
        *outcomes.entry(outcome).or_default() += 1;
    }
}

/// Send one probe and write its row. Returns its outcome.
async fn probe(ctx: Arc<ProbeContext>, id: u64, view: ChainView, stop: watch::Receiver<bool>) -> String {
    let sent_at = Instant::now();
    let mut row = ProbeRow {
        id,
        t_send_ms: ctx.elapsed_ms(),
        block_at_send: view.block,
        base_fee_at_send: view.base_fee,
        next_base_fee: view.next_base_fee,
        target: view.target,
        segment: view.segment,
        ..ProbeRow::default()
    };
    if let Err(error) = execute(&ctx, &mut row, sent_at, stop).await {
        row.outcome = "error".to_string();
        row.reject_message = Some(format!("{error:#}"));
    }
    if let (Some(gas_used), Some(price)) = (row.gas_used, row.effective_gas_price) {
        row.fee_paid_wei = gas_used.checked_mul(price);
        row.exceeds_fee_budget = row.fee_paid_wei.is_some_and(|paid| paid > ctx.fee_budget_wei);
    }
    let outcome = row.outcome.clone();
    if let Err(error) = ctx.out.write(&Row::Probe(Box::new(row))).await {
        eprintln!("cannot write probe {id}: {error:#}");
    }
    outcome
}

async fn execute(ctx: &ProbeContext, row: &mut ProbeRow, sent_at: Instant, stop: watch::Receiver<bool>) -> Result<()> {
    let fees = match ctx.blokli.recommended_fees().await? {
        Some(fees) => fees,
        None => {
            // The connector signs with its own defaults when a fee is missing from `chainInfo`.
            let Some(fees) = ctx.fallback else {
                row.outcome = "no_estimate".to_string();
                return Ok(());
            };
            row.sent_without_estimate = true;
            fees
        }
    };
    // The connector never signs a tip above the max fee.
    let fees = Fees {
        max_priority_fee_per_gas: fees.max_priority_fee_per_gas.min(fees.max_fee_per_gas),
        ..fees
    };
    row.max_fee = Some(fees.max_fee_per_gas);
    row.tip = Some(fees.max_priority_fee_per_gas);

    let signer = probe_signer(row.id)?;
    let address = format!("{:#x}", signer.address());
    ctx.rpc.set_balance(&address, FUNDING_WEI).await?;
    let nonce = ctx.rpc.nonce(&address).await?;
    let raw = sign_transfer(&signer, ctx.chain_id, nonce, ctx.gas_limit, fees)?;

    match ctx.blokli.send_async(&raw).await? {
        SendOutcome::Rejected { code, message } => {
            row.outcome = "rejected".to_string();
            row.connector_reaction = Some(connector_reaction(&code).to_string());
            row.reject_code = Some(code);
            row.reject_message = message;
            Ok(())
        }
        SendOutcome::Accepted { id, hash } => {
            row.tx_hash = Some(hash.clone());
            follow(ctx, row, sent_at, stop, &id, &hash).await
        }
    }
}

/// Poll the receipt and blokli's status until the transaction concludes or the run is over.
async fn follow(
    ctx: &ProbeContext,
    row: &mut ProbeRow,
    sent_at: Instant,
    mut stop: watch::Receiver<bool>,
    id: &str,
    hash: &str,
) -> Result<()> {
    loop {
        if row.block_included.is_none() {
            if let Some(receipt) = ctx.rpc.receipt(hash).await? {
                row.block_included = Some(receipt.block_number);
                row.included_after_ms = Some(elapsed_ms(sent_at));
                row.gas_used = Some(receipt.gas_used);
                row.effective_gas_price = Some(receipt.effective_gas_price);
            }
        }
        // A failed status query is transient: keep polling.
        if let Ok(status) = ctx.blokli.status(id).await {
            row.status = Some(status.status.clone());
            row.unmined_reason = status.unmined_reason.clone();
            if status.is_terminal() {
                row.final_after_ms = Some(elapsed_ms(sent_at));
                row.outcome = match status.status.as_str() {
                    "CONFIRMED" => "confirmed",
                    "REVERTED" => "reverted",
                    "TIMEOUT" => "timeout",
                    _ => "failed",
                }
                .to_string();
                return Ok(());
            }
        }
        tokio::select! {
            () = time::sleep(ctx.poll) => {}
            _ = stop.changed() => {
                row.outcome = "pending_at_end".to_string();
                return Ok(());
            }
        }
    }
}

/// What the connector's sequencer does with a refusal code (`nonce_consumed` in its `sequencer.rs`).
///
/// The sequencer does not retry: it keeps or advances its nonce, or re-reads it from the chain, and hands the error
/// to the caller.
fn connector_reaction(code: &str) -> &'static str {
    match code {
        "FEE_TOO_LOW" | "INSUFFICIENT_FUNDS" => "not submitted, nonce kept",
        "NONCE_TOO_LOW" | "REPLACEMENT_UNDERPRICED" => "nonce consumed",
        _ => "unknown, nonce re-read from chain",
    }
}

/// The account of probe `id`. Each probe has its own, so a stuck one cannot block the nonces of the next.
fn probe_signer(id: u64) -> Result<PrivateKeySigner> {
    let mut key = [0u8; 32];
    key[0] = 0x01;
    key[24..].copy_from_slice(&id.to_be_bytes());
    PrivateKeySigner::from_bytes(&B256::from(key)).context("invalid probe key")
}

/// A signed native transfer of 1 wei, as a hex string.
fn sign_transfer(signer: &PrivateKeySigner, chain_id: u64, nonce: u64, gas_limit: u64, fees: Fees) -> Result<String> {
    let tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit,
        max_fee_per_gas: u128::from(fees.max_fee_per_gas),
        max_priority_fee_per_gas: u128::from(fees.max_priority_fee_per_gas),
        to: TxKind::Call(Address::repeat_byte(0x22)),
        value: U256::from(1u64),
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let signature = signer
        .sign_hash_sync(&tx.signature_hash())
        .context("cannot sign probe")?;
    let mut raw = Vec::new();
    tx.into_signed(signature).encode_2718(&mut raw);
    Ok(format!("0x{}", hex::encode(raw)))
}

#[cfg(test)]
mod tests {
    use super::{connector_reaction, probe_signer, sign_transfer};
    use crate::blokli::Fees;

    #[test]
    fn refusals_are_classified_like_the_connector() {
        assert_eq!(connector_reaction("FEE_TOO_LOW"), "not submitted, nonce kept");
        assert_eq!(connector_reaction("INSUFFICIENT_FUNDS"), "not submitted, nonce kept");
        assert_eq!(connector_reaction("NONCE_TOO_LOW"), "nonce consumed");
        assert_eq!(connector_reaction("REPLACEMENT_UNDERPRICED"), "nonce consumed");
        assert_eq!(connector_reaction("RPC_ERROR"), "unknown, nonce re-read from chain");
    }

    #[test]
    fn probes_have_distinct_accounts() {
        let a = probe_signer(0).map(|s| s.address());
        let b = probe_signer(1).map(|s| s.address());
        assert!(a.is_ok() && b.is_ok());
        assert_ne!(a.ok(), b.ok());
    }

    #[test]
    fn signed_transfer_is_an_eip1559_transaction() {
        let signer = probe_signer(0).expect("signer");
        let fees = Fees {
            max_fee_per_gas: 50_000_000,
            max_priority_fee_per_gas: 100,
        };
        let raw = sign_transfer(&signer, 31_337, 0, 21_000, fees).expect("signed");
        assert!(raw.starts_with("0x02"));
    }
}
