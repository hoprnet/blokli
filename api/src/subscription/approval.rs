//! `safeHoprApproval`: the stored Channels allowance of one indexed Safe, then each committed change.

use std::{result::Result as StdResult, sync::Arc};

use async_broadcast::{Receiver, RecvError};
use async_graphql::Result;
use async_stream::try_stream;
use blokli_api_types::{SafeHoprApproval, TokenValueString};
use blokli_chain_indexer::state::IndexerEvent;
use futures::Stream;
use hopr_types::primitive::prelude::{Address, HoprBalance, ToHex};
use tracing::{info, warn};

use crate::errors;

fn approval(owner: Address, spender: Address, allowance: HoprBalance) -> SafeHoprApproval {
    SafeHoprApproval {
        owner: owner.to_hex(),
        spender: spender.to_hex(),
        allowance: TokenValueString(allowance.to_string()),
    }
}

fn shutdown(result: StdResult<(), RecvError>) -> Result<()> {
    match result {
        Ok(()) => info!("safeHoprApproval subscription shutting down due to reorg"),
        Err(RecvError::Closed) => warn!("Shutdown channel closed for safeHoprApproval"),
        Err(RecvError::Overflowed(count)) => {
            return Err(errors::graphql_subscription_snapshot_lagged_error(
                "safeHoprApproval shutdown signal",
                count,
            ));
        }
    }
    Ok(())
}

/// Streams the stored allowance of `safe` to `spender` (the Channels contract), then each stored change.
///
/// `stored` is the allowance read from the index under the coordination lock that also registered
/// `event_receiver`, so no committed change is lost between the read and the first update. `None` means the Safe
/// is indexed but its allowance has not been read yet: the stream starts with the first stored value.
pub(super) fn safe_hopr_approval_stream(
    safe: Address,
    spender: Address,
    stored: Option<HoprBalance>,
    mut event_receiver: Receiver<Arc<IndexerEvent>>,
    mut shutdown_receiver: Receiver<()>,
) -> impl Stream<Item = Result<SafeHoprApproval>> {
    try_stream! {
        let mut last_allowance = stored;
        if let Some(allowance) = stored {
            yield approval(safe, spender, allowance);
        }

        loop {
            let event = tokio::select! {
                biased;
                result = shutdown_receiver.recv() => shutdown(result).map(|()| None),
                result = event_receiver.recv() => {
                    match result {
                        Ok(event) => Ok(Some(event)),
                        Err(RecvError::Closed) => {
                            info!("Event bus closed, ending safeHoprApproval subscription");
                            Ok(None)
                        }
                        Err(RecvError::Overflowed(count)) => {
                            Err(errors::graphql_subscription_snapshot_lagged_error(
                                "safeHoprApproval event bus", count,
                            ))
                        }
                    }
                }
            }?;
            let Some(event) = event else { return; };
            if let IndexerEvent::SafeHoprAllowanceUpdated { safe: event_safe, allowance } = *event
                && event_safe == safe
                && last_allowance != Some(allowance)
            {
                last_allowance = Some(allowance);
                yield approval(safe, spender, allowance);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, LazyLock},
        time::Duration,
    };

    use async_broadcast::{Sender, broadcast};
    use async_graphql::{Error, Result, Value};
    use blokli_api_types::SafeHoprApproval;
    use blokli_chain_indexer::state::IndexerEvent;
    use futures::{StreamExt, poll, stream::BoxStream};
    use hopr_types::primitive::prelude::{Address, HoprBalance};

    use super::safe_hopr_approval_stream;
    use crate::errors;

    static OWNER: LazyLock<Address> = LazyLock::new(|| [0xab; 20].into());
    static SPENDER: LazyLock<Address> = LazyLock::new(|| [0xcd; 20].into());
    static OTHER: LazyLock<Address> = LazyLock::new(|| [0xef; 20].into());

    type ApprovalStream = BoxStream<'static, Result<SafeHoprApproval>>;

    fn stream(stored: Option<HoprBalance>, capacity: usize) -> (Sender<Arc<IndexerEvent>>, Sender<()>, ApprovalStream) {
        let (mut events, receiver) = broadcast(capacity);
        events.set_overflow(true);
        let (mut shutdown, shutdown_receiver) = broadcast(capacity);
        shutdown.set_overflow(true);
        let stream = safe_hopr_approval_stream(*OWNER, *SPENDER, stored, receiver, shutdown_receiver).boxed();
        (events, shutdown, stream)
    }

    fn update(safe: Address, amount: u64) -> Arc<IndexerEvent> {
        Arc::new(IndexerEvent::SafeHoprAllowanceUpdated {
            safe,
            allowance: HoprBalance::new_base(amount),
        })
    }

    async fn next(stream: &mut ApprovalStream) -> Option<Result<SafeHoprApproval>> {
        tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("subscription did not make progress")
    }

    fn assert_code(error: &Error, code: &str) {
        assert_eq!(
            error.extensions.as_ref().and_then(|extensions| extensions.get("code")),
            Some(&Value::from(code)),
        );
    }

    #[tokio::test]
    async fn stored_value_preserves_full_precision_and_normalizes_addresses() {
        let amount: HoprBalance = "115792089237316195423570985008687907853269984665640564039457.584007913129639935 \
                                   wxHOPR"
            .parse()
            .unwrap();
        let (_events, _shutdown, mut stream) = stream(Some(amount), 4);
        let first = next(&mut stream).await.unwrap().unwrap();
        assert_eq!(first.owner, "0xabababababababababababababababababababab");
        assert_eq!(first.spender, "0xcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd");
        assert_eq!(first.allowance.0.parse::<HoprBalance>().unwrap(), amount);
    }

    #[tokio::test]
    async fn streams_changes_of_its_safe_only_and_skips_repeated_values() {
        let (events, _shutdown, mut stream) = stream(Some(HoprBalance::new_base(10)), 9);
        events
            .try_broadcast(Arc::new(IndexerEvent::SafeDeployed(*OWNER)))
            .unwrap();
        events.try_broadcast(update(*OTHER, 3)).unwrap();
        // Skip a value equal to the stored one and consecutive duplicates, but keep later changes back to a
        // previously sent value and revocation to zero.
        for amount in [10, 3, 3, 10, 0, 0] {
            events.try_broadcast(update(*OWNER, amount)).unwrap();
        }
        for expected in [10, 3, 10, 0] {
            let item = next(&mut stream).await.unwrap().unwrap();
            assert_eq!(item.allowance.0, HoprBalance::new_base(expected).to_string());
        }
        assert!(poll!(stream.next()).is_pending());
    }

    #[tokio::test]
    async fn safe_without_stored_allowance_starts_with_its_first_update() {
        let (events, _shutdown, mut stream) = stream(None, 4);
        assert!(poll!(stream.next()).is_pending());
        events.try_broadcast(update(*OWNER, 7)).unwrap();
        let item = next(&mut stream).await.unwrap().unwrap();
        assert_eq!(item.allowance.0, HoprBalance::new_base(7).to_string());
    }

    #[tokio::test]
    async fn reorg_takes_priority_over_buffered_live_updates() {
        let (events, shutdown, mut stream) = stream(Some(HoprBalance::new_base(10)), 4);
        next(&mut stream).await.unwrap().unwrap();
        events.try_broadcast(update(*OWNER, 1)).unwrap();
        shutdown.try_broadcast(()).unwrap();
        assert!(next(&mut stream).await.is_none());
    }

    #[tokio::test]
    async fn event_overflow_reports_lag_and_ends_the_stream() {
        let (events, _shutdown, mut stream) = stream(Some(HoprBalance::new_base(10)), 1);
        next(&mut stream).await.unwrap().unwrap();
        events.try_broadcast(update(*OWNER, 1)).unwrap();
        events.try_broadcast(update(*OWNER, 2)).unwrap();
        assert_code(
            &next(&mut stream).await.unwrap().unwrap_err(),
            errors::codes::SUBSCRIPTION_LAGGED,
        );
        assert!(next(&mut stream).await.is_none());
    }

    #[tokio::test]
    async fn shutdown_overflow_reports_lag_and_ends_the_stream() {
        let (_events, shutdown, mut stream) = stream(None, 1);
        shutdown.try_broadcast(()).unwrap();
        shutdown.try_broadcast(()).unwrap();
        assert_code(
            &next(&mut stream).await.unwrap().unwrap_err(),
            errors::codes::SUBSCRIPTION_LAGGED,
        );
        assert!(next(&mut stream).await.is_none());
    }

    #[tokio::test]
    async fn closing_the_event_bus_ends_the_stream() {
        let (events, _shutdown, mut stream) = stream(Some(HoprBalance::new_base(10)), 4);
        next(&mut stream).await.unwrap().unwrap();
        drop(events);
        assert!(next(&mut stream).await.is_none());
    }

    #[tokio::test]
    async fn closing_the_shutdown_bus_ends_the_stream() {
        let (_events, shutdown, mut stream) = stream(None, 4);
        drop(shutdown);
        assert!(next(&mut stream).await.is_none());
    }
}
