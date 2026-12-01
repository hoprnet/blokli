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

#[cfg(test)]
mod tests;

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
