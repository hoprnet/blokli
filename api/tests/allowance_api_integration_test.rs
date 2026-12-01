//! Integration tests for the Safe Channels allowance API: the `safeHoprAllowance` query and the `safeHoprApproval`
//! subscription.
//!
//! Both serve the allowance stored for indexed Safes; no RPC call is made.

mod common;

use std::time::Duration;

use async_graphql::{Response, Schema};
use blokli_api::{mutation::MutationRoot, query::QueryRoot, subscription::SubscriptionRoot};
use blokli_chain_indexer::state::IndexerEvent;
use blokli_db::{
    db::BlokliDb, safe_allowance::BlokliDbSafeAllowanceOperations, safe_contracts::BlokliDbSafeContractOperations,
};
use futures::{StreamExt, stream::BoxStream};
use hopr_types::primitive::{
    prelude::{HoprBalance, U256},
    primitives::Address,
    traits::ToHex,
};
use serde_json::Value;

type TestSchema = Schema<QueryRoot, MutationRoot, SubscriptionRoot>;

fn safe() -> Address {
    Address::from([0x5a; 20])
}

async fn indexed_safe_with_allowance(allowance: Option<HoprBalance>) -> anyhow::Result<BlokliDb> {
    let db = BlokliDb::new_in_memory().await?;
    db.create_safe_contract(
        None,
        safe(),
        Address::from([0x11; 20]),
        Address::from([0x22; 20]),
        1,
        0,
        0,
    )
    .await?;
    if let Some(allowance) = allowance {
        db.set_safe_channels_allowance(None, safe(), allowance, (2, 0, 0))
            .await?;
    }
    Ok(db)
}

async fn query_allowance(schema: &TestSchema, address: &str) -> anyhow::Result<Value> {
    let response = schema
        .execute(format!(
            r#"query {{
                safeHoprAllowance(address: "{address}") {{
                    __typename
                    ... on SafeHoprAllowance {{ address allowance }}
                    ... on InvalidAddressError {{ code message address }}
                    ... on QueryFailedError {{ code message }}
                }}
            }}"#
        ))
        .await;
    anyhow::ensure!(response.errors.is_empty(), "GraphQL errors: {:?}", response.errors);
    Ok(response.data.into_json()?["safeHoprAllowance"].clone())
}

fn subscribe(schema: &TestSchema, address: &str) -> BoxStream<'static, Response> {
    schema
        .execute_stream(format!(
            r#"subscription {{ safeHoprApproval(address: "{address}") {{ owner spender allowance }} }}"#
        ))
        .boxed()
}

async fn next_allowance(stream: &mut BoxStream<'static, Response>) -> anyhow::Result<String> {
    let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("subscription ended"))?;
    anyhow::ensure!(response.errors.is_empty(), "GraphQL errors: {:?}", response.errors);
    Ok(response.data.into_json()?["safeHoprApproval"]["allowance"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

fn allowance_update(safe: Address, allowance: HoprBalance) -> IndexerEvent {
    IndexerEvent::SafeHoprAllowanceUpdated { safe, allowance }
}

#[tokio::test]
async fn invalid_addresses_return_invalid_address_error() -> anyhow::Result<()> {
    let db = indexed_safe_with_allowance(None).await?;
    let (schema, _state) = common::create_test_schema(&db);

    for address in [
        "not_an_address",
        "0xinvalid",
        "0x123",
        "0xZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ",
    ] {
        let result = query_allowance(&schema, address).await?;
        assert_eq!(result["__typename"], "InvalidAddressError", "for {address}");
        assert_eq!(result["code"], "INVALID_ADDRESS", "for {address}");
    }
    Ok(())
}

#[tokio::test]
async fn query_serves_the_stored_allowance_of_an_indexed_safe() -> anyhow::Result<()> {
    let max = HoprBalance::from(U256::MAX);
    let db = indexed_safe_with_allowance(Some(max)).await?;
    let (schema, _state) = common::create_test_schema(&db);

    for address in [safe().to_hex(), safe().to_hex().trim_start_matches("0x").to_string()] {
        let result = query_allowance(&schema, &address).await?;
        assert_eq!(result["__typename"], "SafeHoprAllowance");
        assert_eq!(
            result["allowance"]
                .as_str()
                .map(str::parse::<HoprBalance>)
                .transpose()?,
            Some(max)
        );
    }
    Ok(())
}

#[tokio::test]
async fn query_returns_not_found_for_unindexed_or_unread_safes() -> anyhow::Result<()> {
    // Indexed, but the allowance has not been read yet.
    let db = indexed_safe_with_allowance(None).await?;
    let (schema, _state) = common::create_test_schema(&db);

    for (address, message) in [
        (safe().to_hex(), "Safe allowance not found"),
        (Address::from([0x77; 20]).to_hex(), "Safe not found"),
    ] {
        let result = query_allowance(&schema, &address).await?;
        assert_eq!(result["__typename"], "QueryFailedError", "for {address}");
        assert_eq!(result["code"], "NOT_FOUND", "for {address}");
        assert!(
            result["message"].as_str().unwrap_or_default().starts_with(message),
            "for {address}: {result}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn subscription_rejects_a_safe_that_is_not_indexed() -> anyhow::Result<()> {
    let db = indexed_safe_with_allowance(Some(HoprBalance::new_base(1))).await?;
    let (schema, _state) = common::create_test_schema(&db);
    let mut stream = subscribe(&schema, &Address::from([0x77; 20]).to_hex());

    let response = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("subscription ended without a response"))?;
    let error = response
        .errors
        .first()
        .ok_or_else(|| anyhow::anyhow!("expected an error, got {:?}", response.data))?;
    assert_eq!(
        error
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.get("code"))
            .map(ToString::to_string)
            .as_deref(),
        Some("\"NOT_FOUND\"")
    );
    Ok(())
}

#[tokio::test]
async fn subscription_streams_the_stored_allowance_then_changes_of_the_safe() -> anyhow::Result<()> {
    let db = indexed_safe_with_allowance(Some(HoprBalance::new_base(1000))).await?;
    let (schema, state) = common::create_test_schema(&db);
    let mut stream = subscribe(&schema, &safe().to_hex());

    assert_eq!(
        next_allowance(&mut stream).await?,
        HoprBalance::new_base(1000).to_string()
    );

    state.publish_event(allowance_update(Address::from([0x77; 20]), HoprBalance::new_base(1)));
    state.publish_event(allowance_update(safe(), HoprBalance::new_base(1000)));
    state.publish_event(allowance_update(safe(), HoprBalance::new_base(962)));
    assert_eq!(
        next_allowance(&mut stream).await?,
        HoprBalance::new_base(962).to_string()
    );
    Ok(())
}

#[tokio::test]
async fn subscription_of_a_safe_without_stored_allowance_waits_for_its_first_value() -> anyhow::Result<()> {
    let db = indexed_safe_with_allowance(None).await?;
    let (schema, state) = common::create_test_schema(&db);
    let mut stream = subscribe(&schema, &safe().to_hex());

    assert!(
        tokio::time::timeout(Duration::from_millis(200), stream.next())
            .await
            .is_err(),
        "nothing is stored yet"
    );
    state.publish_event(allowance_update(safe(), HoprBalance::new_base(500)));
    assert_eq!(
        next_allowance(&mut stream).await?,
        HoprBalance::new_base(500).to_string()
    );
    Ok(())
}
