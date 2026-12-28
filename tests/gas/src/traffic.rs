//! Transactions from other users of the chain, signed without asking blokli for fees.
//!
//! The tip blokli recommends is the median of the tips paid on the chain over the last blocks. When the probes are the
//! only transactions, they feed their own tip back into that median. These transactions set it the way a busy chain
//! does.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use hopr_bindings::exports::alloy::{primitives::B256, signers::local::PrivateKeySigner};
use tokio::time;

use crate::{blokli::Fees, probe::sign_transfer, rpc::Rpc};

/// Balance given to the account of each transaction, in wei (1 xDAI).
const FUNDING_WEI: u128 = 1_000_000_000_000_000_000;

/// Gas limit of a transfer.
const TRANSFER_GAS: u64 = 21_000;

/// Quantiles of the tip of a transaction, in per mille and wei.
///
/// Taken from the per-block 10th, 50th and 90th percentile tips of 1,024 consecutive Gnosis Chain blocks, sampled on
/// 2026-12-15 from the public RPC with `eth_feeHistory`: the median over blocks of each percentile was 1 wei,
/// 50,000,000 wei and 1,499,959,326 wei. The ends are an assumption.
const TIP_QUANTILES: [(u64, u64); 5] = [
    (0, 1),
    (100, 1),
    (500, 50_000_000),
    (900, 1_500_000_000),
    (1000, 5_000_000_000),
];

/// How many transactions of other users were sent.
#[derive(Debug, Default)]
pub struct Counts {
    /// Accepted by the node
    pub sent: AtomicU64,
    /// Refused by the node or not sent
    pub failed: AtomicU64,
}

/// Small deterministic generator (xorshift64*).
#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// The tip at `per_mille` of the distribution, interpolated geometrically between the quantiles.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn tip_at(per_mille: u64) -> u64 {
    let per_mille = per_mille.min(1000);
    for pair in TIP_QUANTILES.windows(2) {
        let [(q0, v0), (q1, v1)] = [pair[0], pair[1]];
        if per_mille <= q1 {
            if q1 == q0 || v0 == v1 {
                return v1;
            }
            let t = (per_mille - q0) as f64 / (q1 - q0) as f64;
            // The value is finite and between `v0` and `v1`, so the cast cannot truncate.
            return ((v0 as f64) * ((v1 as f64) / (v0 as f64)).powf(t)).round() as u64;
        }
    }
    TIP_QUANTILES[TIP_QUANTILES.len() - 1].1
}

/// The account of transaction `id`. Each has its own, so none waits for another.
fn signer(id: u64) -> Result<PrivateKeySigner> {
    let mut key = [0u8; 32];
    key[0] = 0x02;
    key[24..].copy_from_slice(&id.to_be_bytes());
    PrivateKeySigner::from_bytes(&B256::from(key)).context("invalid traffic key")
}

/// Send between `min` and `max` transactions, evenly, for every new block until aborted.
pub async fn run(rpc: Rpc, chain_id: u64, min: u64, max: u64, seed: u64, poll: Duration, counts: Arc<Counts>) {
    let mut rng = Rng::new(seed ^ 0x7472_6166);
    let mut seen: Option<u64> = None;
    let mut id: u64 = 0;
    loop {
        time::sleep(poll).await;
        let Ok(block) = rpc.latest_block().await else {
            continue;
        };
        if seen == Some(block.number) {
            continue;
        }
        seen = Some(block.number);
        for _ in 0..min + rng.next_u64() % (max - min + 1) {
            let tip = tip_at(rng.next_u64() % 1001);
            // The next base fee rises by at most an eighth, so twice the current one always covers it.
            let fees = Fees {
                max_fee_per_gas: block.base_fee.saturating_mul(2).saturating_add(tip),
                max_priority_fee_per_gas: tip,
            };
            id += 1;
            if send(&rpc, chain_id, id, fees).await.is_ok() {
                counts.sent.fetch_add(1, Ordering::Relaxed);
            } else if counts.failed.fetch_add(1, Ordering::Relaxed).is_multiple_of(50) {
                eprintln!("traffic transaction refused or failed");
            }
        }
    }
}

async fn send(rpc: &Rpc, chain_id: u64, id: u64, fees: Fees) -> Result<()> {
    let signer = signer(id)?;
    rpc.set_balance(&format!("{:#x}", signer.address()), FUNDING_WEI)
        .await?;
    let raw = sign_transfer(&signer, chain_id, 0, TRANSFER_GAS, fees)?;
    rpc.send_raw(&raw).await
}

#[cfg(test)]
mod tests {
    use super::{Rng, signer, tip_at};

    #[test]
    fn tips_follow_the_sampled_quantiles() {
        assert_eq!(tip_at(0), 1);
        assert_eq!(tip_at(100), 1);
        assert_eq!(tip_at(500), 50_000_000);
        assert_eq!(tip_at(900), 1_500_000_000);
        assert_eq!(tip_at(1000), 5_000_000_000);
        let mut last = 0;
        for per_mille in 0..=1000 {
            let tip = tip_at(per_mille);
            assert!(tip >= last, "tips fall at {per_mille}");
            last = tip;
        }
    }

    #[test]
    fn transactions_have_distinct_accounts() {
        let a = signer(1).map(|s| s.address());
        let b = signer(2).map(|s| s.address());
        assert!(a.is_ok() && b.is_ok());
        assert_ne!(a.ok(), b.ok());
    }

    #[test]
    fn the_count_per_block_stays_in_range_and_reaches_both_ends() {
        let mut rng = Rng::new(1);
        let counts: Vec<u64> = (0..10_000).map(|_| 8 + rng.next_u64() % 4).collect();
        assert!(counts.iter().all(|n| (8..=11).contains(n)));
        assert!(counts.contains(&8) && counts.contains(&11));
    }
}
