//! JSON-RPC access to the anvil node: block reads, base fee control and account funding.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

/// Parse a `0x` prefixed hexadecimal quantity.
pub fn parse_hex_u64(value: &str) -> Result<u64> {
    let digits = value.strip_prefix("0x").unwrap_or(value);
    u64::from_str_radix(digits, 16).with_context(|| format!("invalid hex quantity {value}"))
}

/// A mined block, reduced to what the harness records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockInfo {
    /// Block number
    pub number: u64,
    /// Base fee per gas in wei
    pub base_fee: u64,
}

/// What the receipt of an included transaction says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptInfo {
    /// Block the transaction was included in
    pub block_number: u64,
    /// Gas used by the transaction
    pub gas_used: u64,
    /// Price per gas actually paid, in wei
    pub effective_gas_price: u64,
    /// Whether the transaction succeeded
    pub success: bool,
}

/// Client of the anvil JSON-RPC endpoint.
#[derive(Debug, Clone)]
pub struct Rpc {
    client: reqwest::Client,
    url: String,
}

impl Rpc {
    /// Create a client for `url`.
    pub fn new(url: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            url: url.to_string(),
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let response: Value = self
            .client
            .post(&self.url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .with_context(|| format!("{method} request failed"))?
            .json()
            .await
            .with_context(|| format!("{method} response is not JSON"))?;
        if let Some(error) = response.get("error") {
            bail!("{method} returned an error: {error}");
        }
        response
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method} response has no result"))
    }

    /// The latest block.
    pub async fn latest_block(&self) -> Result<BlockInfo> {
        let block = self.call("eth_getBlockByNumber", json!(["latest", false])).await?;
        let number = block
            .get("number")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("block has no number"))?;
        let base_fee = block
            .get("baseFeePerGas")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("block has no base fee"))?;
        Ok(BlockInfo {
            number: parse_hex_u64(number)?,
            base_fee: parse_hex_u64(base_fee)?,
        })
    }

    /// Set the base fee of the next block mined.
    pub async fn set_next_base_fee(&self, base_fee: u64) -> Result<()> {
        self.call("anvil_setNextBlockBaseFeePerGas", json!([format!("{base_fee:#x}")]))
            .await
            .map(|_| ())
    }

    /// The number of transactions `address` has sent.
    pub async fn nonce(&self, address: &str) -> Result<u64> {
        let count = self.call("eth_getTransactionCount", json!([address, "latest"])).await?;
        parse_hex_u64(
            count
                .as_str()
                .ok_or_else(|| anyhow!("transaction count is not a string"))?,
        )
    }

    /// Set the balance of `address` to `wei`.
    pub async fn set_balance(&self, address: &str, wei: u128) -> Result<()> {
        self.call("anvil_setBalance", json!([address, format!("{wei:#x}")]))
            .await
            .map(|_| ())
    }

    /// Broadcast a signed transaction.
    pub async fn send_raw(&self, raw_hex: &str) -> Result<()> {
        self.call("eth_sendRawTransaction", json!([raw_hex])).await.map(|_| ())
    }

    /// The receipt of the transaction with `hash`, once it is included.
    pub async fn receipt(&self, hash: &str) -> Result<Option<ReceiptInfo>> {
        let receipt = self.call("eth_getTransactionReceipt", json!([hash])).await?;
        if receipt.is_null() {
            return Ok(None);
        }
        let field = |name: &str| -> Result<u64> {
            let value = receipt
                .get(name)
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("receipt has no {name}"))?;
            parse_hex_u64(value)
        };
        Ok(Some(ReceiptInfo {
            block_number: field("blockNumber")?,
            gas_used: field("gasUsed")?,
            effective_gas_price: field("effectiveGasPrice")?,
            success: field("status")? == 1,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::parse_hex_u64;

    #[test]
    fn parses_prefixed_and_bare_hex() {
        assert_eq!(parse_hex_u64("0x14").ok(), Some(20));
        assert_eq!(parse_hex_u64("14").ok(), Some(20));
        assert!(parse_hex_u64("0xzz").is_err());
    }
}
