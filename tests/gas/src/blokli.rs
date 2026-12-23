//! GraphQL access to blokli: the fee estimate, transaction submission and status.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

const CHAIN_INFO_QUERY: &str = "{ chainInfo { __typename ... on ChainInfo { maxFeePerGas maxPriorityFeePerGas } ... \
                                on QueryFailedError { code message } } }";

const SEND_ASYNC_MUTATION: &str = "mutation($raw: String!) { sendTransactionAsync(input: {rawTransaction: $raw}) { \
                                   __typename ... on Transaction { id status transactionHash } ... on \
                                   DeduplicatedTransaction { transaction { id status transactionHash } } ... on \
                                   RpcError { code message } } }";

const TRANSACTION_QUERY: &str = "query($id: ID!) { transaction(id: $id) { __typename ... on Transaction { status \
                                 transactionHash diagnosis { reason } } } }";

/// Fees blokli recommends for a transaction signed now, in wei.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fees {
    /// Recommended `maxFeePerGas`
    pub max_fee_per_gas: u64,
    /// Recommended `maxPriorityFeePerGas`
    pub max_priority_fee_per_gas: u64,
}

/// Outcome of handing a transaction to blokli.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Blokli accepted and tracks the transaction.
    Accepted {
        /// Tracking id
        id: String,
        /// Transaction hash
        hash: String,
    },
    /// Blokli or the node refused it.
    Rejected {
        /// Error code, or the GraphQL type name when no code is given
        code: String,
        /// Human-readable message, when given
        message: Option<String>,
    },
}

/// Status of a tracked transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxStatus {
    /// Status name, such as `SUBMITTED` or `CONFIRMED`
    pub status: String,
    /// Why the transaction was not mined, once it timed out
    pub unmined_reason: Option<String>,
}

impl TxStatus {
    /// Whether the status is final.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "CONFIRMED" | "REVERTED" | "TIMEOUT" | "VALIDATION_FAILED" | "SUBMISSION_FAILED"
        )
    }
}

/// Client of the blokli GraphQL endpoint.
#[derive(Debug, Clone)]
pub struct Blokli {
    client: reqwest::Client,
    url: String,
}

fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str()
}

/// Read the fees from a `chainInfo` result, which is either a `ChainInfo` or an error.
fn fees_from_chain_info(info: &Value) -> Result<Option<Fees>> {
    let typename = str_at(info, &["__typename"]).unwrap_or("unknown");
    if typename != "ChainInfo" {
        let code = str_at(info, &["code"]).unwrap_or(typename);
        let message = str_at(info, &["message"]).unwrap_or("no message");
        bail!("chainInfo failed: {code}: {message}");
    }
    let max_fee = str_at(info, &["maxFeePerGas"]);
    let tip = str_at(info, &["maxPriorityFeePerGas"]);
    match (max_fee, tip) {
        (Some(max_fee), Some(tip)) => Ok(Some(Fees {
            max_fee_per_gas: max_fee.parse().context("invalid maxFeePerGas")?,
            max_priority_fee_per_gas: tip.parse().context("invalid maxPriorityFeePerGas")?,
        })),
        _ => Ok(None),
    }
}

impl Blokli {
    /// Create a client for `url`.
    pub fn new(url: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            url: url.to_string(),
        }
    }

    async fn query(&self, query: &str, variables: Value) -> Result<Value> {
        let response: Value = self
            .client
            .post(&self.url)
            .json(&json!({"query": query, "variables": variables}))
            .send()
            .await
            .context("GraphQL request failed")?
            .json()
            .await
            .context("GraphQL response is not JSON")?;
        if let Some(errors) = response.get("errors") {
            bail!("GraphQL errors: {errors}");
        }
        response
            .get("data")
            .cloned()
            .ok_or_else(|| anyhow!("GraphQL response has no data"))
    }

    /// Whether blokli reports itself ready.
    pub async fn is_ready(&self) -> bool {
        let ready_url = self.url.replace("/graphql", "/readyz");
        match self.client.get(ready_url).send().await {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }

    /// The fees blokli recommends now, or `None` when it has no estimate (for example when the fee ceiling is below
    /// the next-block base fee). A query blokli reports as failed is an error.
    pub async fn recommended_fees(&self) -> Result<Option<Fees>> {
        let data = self.query(CHAIN_INFO_QUERY, json!({})).await?;
        let info = data
            .get("chainInfo")
            .ok_or_else(|| anyhow!("no chainInfo in response"))?;
        fees_from_chain_info(info)
    }

    /// Submit a signed raw transaction in tracked mode.
    pub async fn send_async(&self, raw_hex: &str) -> Result<SendOutcome> {
        let data = self.query(SEND_ASYNC_MUTATION, json!({"raw": raw_hex})).await?;
        let result = data
            .get("sendTransactionAsync")
            .ok_or_else(|| anyhow!("no sendTransactionAsync in response"))?;
        let typename = str_at(result, &["__typename"]).unwrap_or("unknown");
        let tracked = match typename {
            "Transaction" => Some(result),
            "DeduplicatedTransaction" => result.get("transaction"),
            _ => None,
        };
        if let Some(tx) = tracked {
            return Ok(SendOutcome::Accepted {
                id: str_at(tx, &["id"]).unwrap_or_default().to_string(),
                hash: str_at(tx, &["transactionHash"]).unwrap_or_default().to_string(),
            });
        }
        Ok(SendOutcome::Rejected {
            code: str_at(result, &["code"]).unwrap_or(typename).to_string(),
            message: str_at(result, &["message"]).map(str::to_string),
        })
    }

    /// The status of the tracked transaction `id`.
    pub async fn status(&self, id: &str) -> Result<TxStatus> {
        let data = self.query(TRANSACTION_QUERY, json!({"id": id})).await?;
        let tx = data
            .get("transaction")
            .filter(|tx| !tx.is_null())
            .ok_or_else(|| anyhow!("transaction {id} is not known"))?;
        Ok(TxStatus {
            status: str_at(tx, &["status"])
                .ok_or_else(|| anyhow!("transaction {id} has no status"))?
                .to_string(),
            unmined_reason: str_at(tx, &["diagnosis", "reason"]).map(str::to_string),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Fees, fees_from_chain_info};

    #[test]
    fn a_failed_chain_info_query_is_an_error_not_a_missing_estimate() {
        let info = json!({"__typename": "QueryFailedError", "code": "QUERY_FAILED", "message": "database down"});
        let error = fees_from_chain_info(&info).expect_err("a failed query");
        assert_eq!(error.to_string(), "chainInfo failed: QUERY_FAILED: database down");
    }

    #[test]
    fn chain_info_without_fees_has_no_estimate() {
        let info = json!({"__typename": "ChainInfo", "maxFeePerGas": null, "maxPriorityFeePerGas": null});
        assert_eq!(fees_from_chain_info(&info).expect("chain info"), None);
        let info = json!({"__typename": "ChainInfo", "maxFeePerGas": "100", "maxPriorityFeePerGas": "10"});
        let fees = Fees {
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
        };
        assert_eq!(fees_from_chain_info(&info).expect("chain info"), Some(fees));
    }
}
