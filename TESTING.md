# Testing Guide

This document provides comprehensive guidance for testing the Blokli indexer and API, with special focus on blockchain reorganization
handling, and edge cases.

## Table of Contents

- [Running Tests](#running-tests)
- [Test Organization](#test-organization)
- [Writing New Tests](#writing-new-tests)
- [Continuous Integration](#continuous-integration)
- [Troubleshooting](#troubleshooting)
- [Additional Resources](#additional-resources)

## Running Tests

### Quick Test Commands

```bash
# Run all tests (requires nix develop shell)
just test

# Run tests for a specific package
just test-package blokli-db

# Run with debug output (single-threaded, shows println!)
just test-debug

# Run specific test by name
cargo test test_temporal_query_at_reorg_boundary -F runtime-tokio -- --nocapture
```

### Manual API Testing (no Docker required)

For interactive exploration — GraphQL playground, manual subscription testing via curl, quick iteration on API behaviour — you can run a
local stack without building a Docker image.

**Terminal 1 — Anvil:**

```bash
anvil --host 0.0.0.0 --port 8545 --block-time 1
```

**Terminal 2 — Deploy contracts, then start bloklid:**

```bash
# Deploy HOPR contracts and write their addresses to a TOML fragment
cargo run --bin blokli-contract-deployer -- --output /tmp/contracts-deploy.toml

# Append the [contracts] section to the SQLite config
cat /tmp/contracts-deploy.toml >> config-sqlite.toml

# Start bloklid with SQLite backend
just run-sqlite
```

The GraphQL playground is available at `http://localhost:8080/graphiql` once bloklid is running.

**Clean up between runs:**

```bash
just clean-sqlite   # removes data/bloklid-index.db and data/bloklid-logs.db
```

Also remove the `[contracts]` block appended to `config-sqlite.toml` before redeploying, or the file will accumulate duplicate sections.

### Post-Test Workflow

Always run the quick check after making changes:

```bash
just quick  # Runs fmt, clippy, and check
```

## Test Organization

### Unit Tests

Unit tests are co-located with the code they test using `#[cfg(test)]` modules:

### Integration Tests

Integration tests are in `bloklid/tests/`:

- **`indexer_startup_test.rs`**: End-to-end indexer tests
  - Indexer startup and shutdown
  - Fast sync mode
  - Start block configuration
  - Mock RPC integration

### PostgreSQL Schema Check

Most tests run on SQLite, which hides type mismatches that only fail on PostgreSQL when a row is decoded (for example an `i64` entity field
over an `INTEGER` column). `db/core/tests/postgres_schema_test.rs` migrates a scratch PostgreSQL database and compares every SeaORM entity
against `information_schema`.

```bash
# Starts a throwaway PostgreSQL server, or uses BLOKLI_TEST_POSTGRES_URL if set
just test-postgres-schema
```

When you add an entity, list it in `all_entities` in that test; the test fails if a table or view has no entity.

### Benchmarks

Criterion benchmarks cover the paths whose cost must not grow with load or history:

- `chain/indexer/benches/event_bus.rs`: delivering events to many subscriptions, with heap allocated per delivery
- `db/core/benches/db_hotpaths.rs`: the per-block log checksum pass and single-safe lookups, on a large seeded history
- `api/benches/channel_graph_snapshot.rs`: the `openedChannelGraphUpdated` snapshot for one and 16 clients, with peak heap

The database benchmarks need a PostgreSQL server whose user may create databases; they skip themselves otherwise. Compare a change against a
saved baseline:

```bash
export BLOKLI_BENCH_POSTGRES_URL=postgres://postgres@127.0.0.1:5432/postgres
benches="-p blokli-chain-indexer -p blokli-db -p blokli-api --bench event_bus --bench db_hotpaths --bench channel_graph_snapshot"
cargo bench --profile candidate $benches -- --save-baseline before
# apply the change, then
cargo bench --profile candidate $benches -- --baseline before
```

## Writing New Tests

### Test Structure

Follow this structure for new tests:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use blokli_db::db::BlokliDb;
    use blokli_db_entity::codegen::{channel, channel_state};
    use sea_orm::{ActiveValue, EntityTrait, ActiveModelTrait};

    #[tokio::test]
    async fn test_your_feature() -> anyhow::Result<()> {
        // 1. Setup: Create in-memory database
        let db = BlokliDb::new_in_memory().await?;

        // 2. Arrange: Create test data
        let test_data = create_test_data(&db).await?;

        // 3. Act: Perform operation under test
        let result = function_under_test(&db, test_data).await?;

        // 4. Assert: Verify results
        assert_eq!(result.expected_field, expected_value);

        Ok(())
    }
}
```

### Best Practices

1. **Use `anyhow::Result<()>`** for test return types
2. **Prefer `new_in_memory()`** for unit tests (faster, isolated)
3. **Use descriptive test names** that explain what is being tested
4. **Test both success and error paths**
5. **Clean up resources** (though in-memory DBs are automatically cleaned up)
6. **Use `#[tokio::test]`** for async tests
7. **Add `-- --nocapture`** to see `println!` output during debugging
8. **Document complex test scenarios** with comments

### Common Patterns

#### Testing with Mock Data

```rust
#[tokio::test]
async fn test_with_mock_data() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;

    // Create mock blockchain position
    let position = BlockPosition {
        block: 1000,
        tx_index: 5,
        log_index: 3,
    };

    // Insert test state
    let state = channel_state::ActiveModel {
        channel_id: ActiveValue::Set(channel_id),
        balance: ActiveValue::Set(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
        published_block: ActiveValue::Set(position.block as i64),
        published_tx_index: ActiveValue::Set(position.tx_index as i64),
        published_log_index: ActiveValue::Set(position.log_index as i64),
        // ... other fields
        ..Default::default()
    };

    state.insert(db.conn(TargetDb::Index)).await?;

    Ok(())
}
```

#### Testing Error Conditions

```rust
#[tokio::test]
async fn test_error_handling() -> anyhow::Result<()> {
    let db = BlokliDb::new_in_memory().await?;

    // Test with an unknown channel ID
    let result = db.get_channel_state_at_block(None, &Hash::default(), 1000).await?;

    // Should return None for non-existent channel
    assert!(result.is_none());

    Ok(())
}
```

## Continuous Integration

Tests run automatically in CI pipelines. Ensure all tests pass before submitting PRs:

```bash
# Run full test suite
just test

# Run formatting and linting
just quick

# Generate documentation
just doc
```

## Integration Stack Block Time and Finality

The Anvil container started through `docker/blokli-anvil-entrypoint.sh` reads its block time from the `ANVIL_BLOCK_TIME` environment
variable and defaults to `1` second. The entrypoint is used by the flake docker image and by the blokli-client integration stack, which
passes the variable through, for example `ANVIL_BLOCK_TIME=2.5`. Anvil 1.10.1-nightly accepts a fractional `--block-time` (2.5 verified).

`just system-test` does not honour the variable: the smoke stack in `tests/smoke/docker-compose.yml` starts Anvil with a hardcoded
`--block-time 1` and bypasses the entrypoint.

The default is unchanged, so runs that do not set the variable keep a 1 second block time.

Finality is fixed in code at 1 confirmation on every network (`bloklid/src/network.rs`).

The expected block time of `AnvilLocalhost` defaults to 1 second in code and does not follow `ANVIL_BLOCK_TIME`. When `ANVIL_BLOCK_TIME` is
changed, set `BLOKLI_EXPECTED_BLOCK_TIME_MS` to the same block time in milliseconds, for example `ANVIL_BLOCK_TIME=2.5` with
`BLOKLI_EXPECTED_BLOCK_TIME_MS=2500`. The Anvil entrypoint reads both variables: it passes `ANVIL_BLOCK_TIME` to Anvil and writes
`BLOKLI_EXPECTED_BLOCK_TIME_MS` as `expected_block_time_ms` into the generated bloklid config. The override must be between 100 and 60000
ms.

## Troubleshooting

### Tests Failing Locally

1. Ensure you're in the nix develop shell: `nix develop`
2. Clean build artifacts: `cargo clean`
3. Rebuild: `just build`
4. Run tests with output: `just test-debug`

### Slow Tests

- Use `new_in_memory()` instead of file-based databases
- Reduce dataset sizes in performance tests
- Run specific tests instead of full suite

### Flaky Tests

- Check for race conditions in concurrent operations
- Ensure proper cleanup between test runs
- Use deterministic random data (seeded RNG)

## Additional Resources

- [SeaORM Testing Guide](https://www.sea-ql.org/SeaORM/docs/write-test/testing/)
- [Tokio Testing Documentation](https://tokio.rs/tokio/topics/testing)
- Design documents in `/design` directory
- Module documentation in source files
