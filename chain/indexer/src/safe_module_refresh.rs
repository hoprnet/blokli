//! Background lookup of the HOPR node management module of Safes.
//!
//! A node-safe registration does not contain the module of the Safe, and the registered address can belong to
//! any contract. Block processing therefore stores the Safe without a module and, once synced, reports it
//! (`IndexerState::mark_safe_module_lookup_pending`). Safes stored during historical sync are picked up from the
//! backlog of Safes without a module, read at startup. This task looks the module up over RPC and sends it to the
//! indexing loop, which stores it between blocks with [`store_safe_module`]. The task never uses the database, so a
//! slow contract cannot hold the processing lock or a database transaction.
//!
//! A failed lookup is retried with backoff. Safes that did not fail before are looked up first, so Safes that keep
//! failing cannot hold back new ones. A lookup that finds no module is repeated a few times, because a node that is
//! some blocks behind does not know a new Safe or its module yet. After [`MAX_NO_MODULE_ANSWERS`] such answers the
//! result is final until the Safe is registered again or the indexer restarts.

use std::{collections::HashMap, future::pending, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use blokli_chain_rpc::HoprIndexerRpcOperations;
use blokli_db::safe_contracts::BlokliDbSafeContractOperations;
use futures::{FutureExt, SinkExt, StreamExt, channel::mpsc::Sender, stream::FuturesUnordered};
use hopr_types::primitive::prelude::Address;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, error, info, warn};

use crate::{IndexerState, safe_owner_refresh::RefreshTimings};

/// Maximum number of concurrent module lookups.
pub(crate) const SAFE_MODULE_LOOKUP_CONCURRENCY: usize = 4;

/// Number of lookups without a module after which a Safe counts as having none.
///
/// With the default [`RefreshTimings`] they spread over about 30 seconds, several blocks of every supported chain.
const MAX_NO_MODULE_ANSWERS: u32 = 6;

/// Wait before a Safe whose module could not be stored is reported again.
const STORE_RETRY_DELAY: Duration = Duration::from_secs(5);

/// A module found on the chain, waiting to be stored by the indexing loop.
#[derive(Debug)]
pub(crate) struct SafeModuleRead {
    pub safe_address: Address,
    pub module_address: Address,
}

struct WaitingLookup {
    /// Lookups that did not find the module, for any reason. Safes with fewer go first.
    failures: u32,
    /// Lookups that were answered, but without a module.
    no_module_answers: u32,
    next_attempt: Instant,
}

/// Selects the next Safe to look up: the one with the fewest failures among those that are due.
fn next_due(waiting: &HashMap<Address, WaitingLookup>, now: Instant) -> Option<Address> {
    waiting
        .iter()
        .filter(|(_, lookup)| lookup.next_attempt <= now)
        .min_by_key(|(_, lookup)| (lookup.failures, lookup.next_attempt))
        .map(|(safe_address, _)| *safe_address)
}

/// Looks up the module of one Safe. The outcome is `Err` with the reason if the lookup has to be retried.
async fn look_up_module<T>(rpc: Arc<T>, safe_address: Address) -> Result<Option<Address>, String>
where
    T: HoprIndexerRpcOperations + Send + Sync + 'static,
{
    // A panic counts as a failure of this Safe only: it must not end the lookups of the others.
    match AssertUnwindSafe(rpc.get_hopr_module_from_safe(safe_address))
        .catch_unwind()
        .await
    {
        Ok(Ok(module)) => Ok(module),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("module lookup panicked".to_string()),
    }
}

/// Looks up the modules of `backlog` and of the Safes reported through `state`, and sends them to `results`.
///
/// The backlog holds the Safes left without a module by earlier runs. It counts as failed once, so it is looked up
/// after the Safes that are reported while the indexer runs.
///
/// Returns only when the indexing loop is gone.
pub(crate) async fn run_safe_module_refresh<T>(
    rpc: Arc<T>,
    state: IndexerState,
    backlog: Vec<Address>,
    mut results: Sender<SafeModuleRead>,
    timings: RefreshTimings,
) where
    T: HoprIndexerRpcOperations + Send + Sync + 'static,
{
    let started = Instant::now();
    let mut waiting = backlog
        .into_iter()
        .map(|safe_address| {
            (
                safe_address,
                WaitingLookup {
                    failures: 1,
                    no_module_answers: 0,
                    next_attempt: started,
                },
            )
        })
        .collect::<HashMap<_, _>>();
    let mut running = FuturesUnordered::new();

    loop {
        let now = Instant::now();
        for safe_address in state.take_pending_safe_module_lookups() {
            // A Safe reported again is due at once and gets all its lookups again, but keeps its failures, and with
            // them its lower priority.
            waiting
                .entry(safe_address)
                .and_modify(|lookup| {
                    lookup.next_attempt = now;
                    lookup.no_module_answers = 0;
                })
                .or_insert(WaitingLookup {
                    failures: 0,
                    no_module_answers: 0,
                    next_attempt: now,
                });
        }

        while running.len() < SAFE_MODULE_LOOKUP_CONCURRENCY {
            let Some(safe_address) = next_due(&waiting, now) else {
                break;
            };
            let (failures, no_module_answers) = waiting
                .remove(&safe_address)
                .map_or((0, 0), |lookup| (lookup.failures, lookup.no_module_answers));
            let rpc = rpc.clone();
            running.push(async move {
                let outcome = look_up_module(rpc, safe_address).await;
                (safe_address, failures, no_module_answers, outcome)
            });
        }

        // With all slots in use only a finished lookup can start the next one.
        let next_retry = (running.len() < SAFE_MODULE_LOOKUP_CONCURRENCY)
            .then(|| waiting.values().map(|lookup| lookup.next_attempt).min())
            .flatten();

        tokio::select! {
            Some((safe_address, failures, no_module_answers, outcome)) = running.next() => match outcome {
                Ok(Some(module_address)) => {
                    if results.send(SafeModuleRead { safe_address, module_address }).await.is_err() {
                        return;
                    }
                }
                Ok(None) => {
                    let no_module_answers = no_module_answers + 1;
                    if no_module_answers >= MAX_NO_MODULE_ANSWERS {
                        info!(%safe_address, "No HOPR module found for Safe");
                    } else {
                        debug!(%safe_address, no_module_answers, "No HOPR module found for Safe yet, asking again");
                        // A report that arrived during the lookup is already waiting and is not replaced.
                        waiting.entry(safe_address).or_insert(WaitingLookup {
                            failures: failures.saturating_add(1),
                            no_module_answers,
                            next_attempt: Instant::now() + timings.delay_after(no_module_answers),
                        });
                    }
                }
                Err(error) => {
                    let failures = failures.saturating_add(1);
                    if failures == 1 {
                        warn!(%safe_address, %error, "failed to look up the Safe module, retrying with backoff");
                    } else {
                        debug!(%safe_address, %error, failures, "Safe module lookup still failing");
                    }
                    waiting.insert(safe_address, WaitingLookup {
                        failures,
                        no_module_answers,
                        next_attempt: Instant::now() + timings.delay_after(failures),
                    });
                }
            },
            () = state.safe_module_lookup_reported() => {}
            () = async {
                match next_retry {
                    Some(at) => sleep_until(at).await,
                    None => pending().await,
                }
            } => {}
        }
    }
}

/// Stores a module found by the task (called by the indexing loop, between blocks).
///
/// Only state without a module is changed, so a module that block processing stored since is kept. After a
/// database error the Safe is reported again.
pub(crate) async fn store_safe_module<Db>(db: &Db, state: &IndexerState, read: SafeModuleRead)
where
    Db: BlokliDbSafeContractOperations + Sync,
{
    let SafeModuleRead {
        safe_address,
        module_address,
    } = read;

    match db.fill_missing_safe_module(None, safe_address, module_address).await {
        Ok(true) => info!(%safe_address, %module_address, "Stored the HOPR module of the Safe"),
        Ok(false) => debug!(%safe_address, %module_address, "Safe already has a module, lookup result ignored"),
        Err(error) => {
            error!(%safe_address, %error, "failed to store the Safe module, retrying shortly");
            // Not immediately: a persistent database error must not turn into a hot loop of RPC calls.
            let state = state.clone();
            tokio::spawn(async move {
                sleep(STORE_RETRY_DELAY).await;
                state.mark_safe_module_lookup_pending(safe_address);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use blokli_chain_rpc::errors::RpcError;
    use blokli_db::db::BlokliDb;
    use futures::channel::mpsc::{Receiver, channel};
    use mockall::Sequence;
    use tokio::time::timeout;

    use super::*;
    use crate::{
        handlers::test_utils::test_helpers::{ClonableMockOperations, MockIndexerRpcOperations},
        utils::AbortOnDrop,
    };

    const SAFE: [u8; 20] = [0x51; 20];
    const MODULE: [u8; 20] = [0x61; 20];

    fn fast_timings() -> RefreshTimings {
        RefreshTimings {
            retry_min: Duration::from_millis(5),
            retry_max: Duration::from_millis(20),
            long_tail_after: 100,
            long_tail: Duration::from_secs(60),
        }
    }

    fn start(
        rpc: MockIndexerRpcOperations,
        backlog: Vec<Address>,
    ) -> (IndexerState, Receiver<SafeModuleRead>, AbortOnDrop) {
        let state = IndexerState::default();
        let (tx, rx) = channel(SAFE_MODULE_LOOKUP_CONCURRENCY);
        let rpc = Arc::new(ClonableMockOperations { inner: Arc::new(rpc) });
        let task = tokio::spawn(run_safe_module_refresh(rpc, state.clone(), backlog, tx, fast_timings()));
        (state, rx, AbortOnDrop(task))
    }

    async fn next_read(results: &mut Receiver<SafeModuleRead>) -> SafeModuleRead {
        timeout(Duration::from_secs(10), results.next())
            .await
            .expect("lookup result in time")
            .expect("lookup task alive")
    }

    #[tokio::test]
    async fn lookup_is_retried_after_errors_and_panics_and_then_stored() -> anyhow::Result<()> {
        let db = BlokliDb::new_in_memory().await?;
        let (safe, module) = (Address::from(SAFE), Address::from(MODULE));
        db.create_safe_contract(None, safe, Address::default(), safe, 1, 0, 0)
            .await?;

        // One expectation per call: a panic poisons the expectation it happens in.
        let mut rpc = MockIndexerRpcOperations::new();
        let mut calls = Sequence::new();
        rpc.expect_get_hopr_module_from_safe()
            .times(1)
            .in_sequence(&mut calls)
            .returning(|_| Err(RpcError::Other("unavailable".into())));
        rpc.expect_get_hopr_module_from_safe()
            .times(1)
            .in_sequence(&mut calls)
            .returning(|_| panic!("lookup panics"));
        rpc.expect_get_hopr_module_from_safe()
            .times(1)
            .in_sequence(&mut calls)
            .returning(move |_| Ok(Some(module)));
        let (state, mut results, _task) = start(rpc, Vec::new());

        state.mark_safe_module_lookup_pending(safe);
        let read = next_read(&mut results).await;
        store_safe_module(&db, &state, read).await;

        let stored = db.get_safe_contract_by_address(None, safe).await?.expect("Safe exists");
        assert_eq!(stored.module_address, module.as_ref().to_vec());
        assert!(db.get_safes_without_module(None).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn safe_without_a_module_is_looked_up_a_limited_number_of_times() {
        let lookups = Arc::new(AtomicU32::new(0));
        let counter = lookups.clone();
        let (without, with, module) = (Address::from(SAFE), Address::from([0x52; 20]), Address::from(MODULE));
        let mut rpc = MockIndexerRpcOperations::new();
        rpc.expect_get_hopr_module_from_safe()
            .withf(move |safe| *safe == without)
            .returning(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            });
        rpc.expect_get_hopr_module_from_safe()
            .withf(move |safe| *safe == with)
            .times(1)
            .returning(move |_| Ok(Some(module)));
        let (state, mut results, _task) = start(rpc, Vec::new());

        state.mark_safe_module_lookup_pending(without);
        timeout(Duration::from_secs(10), async {
            while lookups.load(Ordering::Relaxed) < MAX_NO_MODULE_ANSWERS {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("all lookups in time");
        // Longer than the longest retry delay: one more lookup would be counted.
        sleep(Duration::from_millis(200)).await;
        assert_eq!(lookups.load(Ordering::Relaxed), MAX_NO_MODULE_ANSWERS);

        state.mark_safe_module_lookup_pending(with);
        assert_eq!(next_read(&mut results).await.safe_address, with);
    }

    /// A node that is behind answers without the module first.
    #[tokio::test]
    async fn module_that_appears_after_the_first_lookup_is_found() {
        let (safe, module) = (Address::from(SAFE), Address::from(MODULE));
        let mut rpc = MockIndexerRpcOperations::new();
        let mut calls = Sequence::new();
        rpc.expect_get_hopr_module_from_safe()
            .times(2)
            .in_sequence(&mut calls)
            .returning(|_| Ok(None));
        rpc.expect_get_hopr_module_from_safe()
            .times(1)
            .in_sequence(&mut calls)
            .returning(move |_| Ok(Some(module)));
        let (state, mut results, _task) = start(rpc, Vec::new());

        state.mark_safe_module_lookup_pending(safe);

        assert_eq!(next_read(&mut results).await.module_address, module);
    }

    #[tokio::test]
    async fn reported_safes_are_looked_up_before_the_backlog() {
        let module = Address::from(MODULE);
        let backlog = (1..=20_u8).map(|index| Address::from([index; 20])).collect::<Vec<_>>();
        let reported = Address::from(SAFE);
        let mut rpc = MockIndexerRpcOperations::new();
        rpc.expect_get_hopr_module_from_safe()
            .returning(move |_| Ok(Some(module)));
        let (state, mut results, _task) = start(rpc, backlog.clone());
        // Reported before the task first runs: the test runtime has a single thread.
        state.mark_safe_module_lookup_pending(reported);

        let mut order = Vec::new();
        for _ in 0..=backlog.len() {
            order.push(next_read(&mut results).await.safe_address);
        }

        assert!(order[..SAFE_MODULE_LOOKUP_CONCURRENCY].contains(&reported));
        order.sort();
        let mut expected = [backlog, vec![reported]].concat();
        expected.sort();
        assert_eq!(order, expected);
    }

    #[test]
    fn safes_that_never_failed_are_looked_up_first() {
        let now = Instant::now();
        let lookup = |failures, next_attempt| WaitingLookup {
            failures,
            no_module_answers: 0,
            next_attempt,
        };
        let (failing, fresh, later) = (
            Address::from(SAFE),
            Address::from([0x52; 20]),
            Address::from([0x53; 20]),
        );
        let mut waiting = HashMap::from([
            (failing, lookup(3, now - Duration::from_secs(60))),
            (fresh, lookup(0, now)),
            (later, lookup(0, now + Duration::from_secs(60))),
        ]);

        assert_eq!(next_due(&waiting, now), Some(fresh));
        waiting.remove(&fresh);
        assert_eq!(next_due(&waiting, now), Some(failing));
        waiting.remove(&failing);
        assert_eq!(next_due(&waiting, now), None);
    }
}
