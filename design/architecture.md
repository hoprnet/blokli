# Blokli Architecture

## Document Scope

This document describes the conceptual architecture, component responsibilities, and data flows for Blokli. It intentionally avoids
code-level details and configuration snippets. For schema references, see `design/target-api-schema.graphql` and
`design/target-db-schema.mmd`.

## Table of Contents

- System Overview
- High-Level Component Diagram
- Core Components
- User Flows
- Data Flow Architecture
- Deployment Architectures
- Performance Characteristics
- Security Considerations
- Error Handling Strategy
- Future Architecture Considerations
- Design Principles and Patterns
- Conclusion

## System Overview

Blokli is an on-chain indexer and operations provider for HOPR smart contracts. The system consists of two main components that can run
together or separately:

1. **bloklid**: A daemon that indexes blockchain events and provides transaction submission capabilities
2. **blokli-api**: A GraphQL API server that exposes indexed data and transaction operations

The architecture follows an event-driven model with clear separation between data ingestion (indexer), storage (database), and exposure
(GraphQL API).

## High-Level Component Diagram

```text
┌─────────────────────────────────────────────────────────────────┐
│                           bloklid                                │
│  ┌────────────────────────────────────────────────────────────┐ │
│  │                    Configuration Layer                      │ │
│  │   - TOML config loading & validation                       │ │
│  │   - Signal handling (SIGHUP reload, SIGTERM shutdown)      │ │
│  └────────────────────────────────────────────────────────────┘ │
│                               │                                  │
│      ┌───────────────────────┴──────────────────────┐          │
│      ▼                                               ▼          │
│  ┌──────────────────────┐                  ┌──────────────────┐ │
│  │   BlokliChain        │                  │   API Server     │ │
│  │   - Indexer          │                  │   (optional)     │ │
│  │   - TxExecutor       │                  │                  │ │
│  │   - TxMonitor        │                  └──────────────────┘ │
│  └──────────────────────┘                                       │
└─────────────────────────────────────────────────────────────────┘
                    │
                    ▼
        ┌─────────────────────┐
        │   Blockchain RPC    │
        │   Ethereum/Gnosis   │
        └─────────────────────┘
```

## Core Components

### 1. bloklid Daemon

**Responsibilities**:

- Configuration management with TOML-based file loading, environment variable overrides, and validation
- Signal handling for graceful shutdown and config reload
- Orchestration of BlokliChain and API server components
- Process lifecycle management
- Exposure of operational HTTP endpoints through the embedded API server, including liveness and readiness
- OTLP export of selected telemetry signals (metrics, traces, logs) from the daemon to an external OpenTelemetry collector when
  `telemetry.otlp_endpoint` is configured

**Configuration Layer**: The configuration layer aggregates settings from multiple sources (Env > File > Defaults). It supports canonical
environment variables (e.g. `DATABASE_URL`, `PGHOST`) alongside application-specific variables (`BLOKLI_HOST`, `BLOKLI_INDEXER_FAST_SYNC`)
for flexible deployment in containerized environments.

**Key Features**:

- SIGHUP signal support for configuration reload without restart
- SIGINT/SIGTERM signal handling for graceful component shutdown
- Dual operation modes: standalone indexer or with embedded API server
- Validates configuration against blockchain network parameters at startup

**Lifecycle Flow**:

```text
Startup → Load Config → Validate Network → Initialize Database
    → Create BlokliChain → Start Processes → Signal Loop → Graceful Shutdown
```

### 2. BlokliChain - Core Chain Operations

**Responsibilities**:

- Coordinates all blockchain interactions
- Manages indexer, transaction executor, and transaction monitor
- Provides unified interface to chain operations

**Architecture**:

```text
BlokliChain
├── Indexer (reads blockchain events)
│   ├── Block/Log fetching from RPC
│   ├── Fast sync via snapshots
│   └── Event processing pipeline
├── TransactionExecutor (writes to blockchain)
│   ├── Raw transaction validation
│   ├── Transaction submission (3 modes)
│   └── Confirmation tracking
└── TransactionMonitor (monitors pending txs)
    ├── Background monitoring loop
    ├── Status updates
    └── Timeout handling
```

**Process Types**:

- **Indexer Process**: Continuous blockchain event ingestion with finality awareness
- **TransactionMonitor Process**: Background transaction confirmation tracking and status updates
  - Retains completed transaction results only for a bounded in-memory retention window, while preserving all pending transactions until
    they reach a terminal outcome

### 3. Indexer - Blockchain Event Processing

**Responsibilities**:

- Fetch blocks and logs from Ethereum/Gnosis chain via RPC
- Process and decode HOPR contract events
- Store indexed data in database
- Emit events to subscribers via IndexerState
- Handle blockchain reorganizations

**Event Processing Pipeline**:

```text
RPC Endpoint
     │
     ▼
┌────────────────────┐
│  Block Fetcher     │  ← Streams blocks with logs using filter sets
│  (FilterSet)       │     Configured with contract addresses & topics
└────────────────────┘
     │
     ▼
┌────────────────────┐
│  Fast Sync?        │  ← Optional snapshot download/import
│  (Snapshot Mgr)    │     Accelerates initial synchronization
└────────────────────┘
     │
     ▼
┌────────────────────┐
│  ContractEvent     │  ← Routes events by contract address
│  Handlers          │     Decodes & processes typed events
└────────────────────┘
     │
     ├── Announcements (multiaddress updates)
     ├── Channels (open/close/balance updates)
     ├── Token (HOPR token transfers/approvals)
     ├── SafeRegistry (Safe address linking)
     ├── ServiceRegistry (service entries and service type configuration)
     └── Oracles (ticket price, win probability)
     │
     ▼
┌────────────────────┐
│  Database Storage  │  ← Persistent state with transaction safety
│  (BlokliDb)        │     Event sourcing pattern with version history
└────────────────────┘
     │
     ▼
┌────────────────────┐
│  IndexerState      │  ← Publishes updates to subscribers
│  (Event Bus)       │     Coordinated with watermark synchronization
└────────────────────┘
```

**Key Features**:

- **Fast Sync**: Downloads an archive containing `hopr_logs.sql`, imports the raw logs tables, rebuilds derived state locally, and then
  catches up over RPC from the snapshot watermark for faster initial sync
- **Finality Awareness**: Processes blocks only up to the confirmed tip of the configured confirmation rule. The indexer indexes
  fast-confirmed blocks as soon as the chain reports them. Depth-based deployments keep their fixed wait
- **Chain Tip Tracking**: One background task reads the chain head, derives the confirmed block and publishes it with the health of the Fast
  Confirmation Rule (FCR). FCR is a consensus client feature that reports the fast-confirmed `safe` block
- **Reorg Handling**: The chain tip tracker detects reorganizations by comparing the parent hash of each new block header with the stored
  hash of the block below it. `eth_getLogs` returns no `removed` logs, so detection does not depend on them. Removed logs, when a backend
  does send them, only mark the affected logs. Detection is observability only (log and metrics). Post-finality verification still drives
  recovery
- **Post-Finality Verification**: Re-checks each block that the indexer indexed before it was final, after the chain reports it as final. It
  fetches the logs of the finalized range again through the same endpoint and compares them with the stored logs. If a second comparison
  finds the same difference, the indexer halts, the service reports not ready, and a metric counts the event. The indexer retries a failed
  fetch on the next tip update. The check has three limits: operators can disable it, it stays idle while the endpoint reports no finalized
  block, and canonical logs of Safe contracts that the indexer discovers at runtime are exempt from the missing-from-store check. The check
  still verifies stored Safe logs strictly.
- **Watermark Tracking**: Maintains precise last processed position using (block, tx_index, log_index) triplet for exact resume capability
- **Dual Database Support**: Separates logs (high write volume) from indexed state (frequent reads) to reduce contention

**Contract Event Types**:

- **HoprAnnouncements**: Node multiaddress announcements for network discovery
- **HoprChannels**: Payment channel lifecycle events (open, fund, close)
- **HoprToken**: wxHOPR approvals of tracked Safes to the Channels contract, published as allowance updates after their block commits
- **HoprNodeSafeRegistry**: Safe contract address registration linking accounts to multisig wallets
- **HoprNodeStakeFactory**: Safe contract deployment events with module and owner tracking
- **HoprTicketPriceOracle**: Network-wide ticket price updates
- **HoprWinningProbabilityOracle**: Network-wide winning probability updates
- **Curvy Aggregator**: Pending notes, committed notes, and committed nullifiers, normalized from batched events
- **HoprServiceRegistry**: Permissionless registry of the services nodes offer, together with the configuration of each service type. The
  contract is optional: a network that has not deployed it carries the zero address, and the indexer then leaves that address out of the
  filter set entirely rather than filtering logs on the null address.

### 4. Database Layer

**Database Schema Architecture**:

The target database schema reference lives in `design/target-db-schema.mmd` and should remain consistent with the implemented entities and
migrations.

The database implements an event sourcing pattern with temporal versioning:

**Core Tables**:

- **account**: Immutable node identities (keyid, chain_key, packet_key)
- **account_state**: Version history of account states (Safe linking) with position tracking
- **announcement**: Multiaddress announcements with position tracking
- **channel**: Immutable payment channel identities linking source/destination accounts
- **channel_state**: Version history of channel states (balance, status, epoch) with position tracking
- **hopr_safe_contract**: Safe contract deployments with module addresses and owner chain keys
- **hopr_balance**: Current wxHOPR token balances indexed by address
- **native_balance**: Current native token balances indexed by address
- **chain_info**: Singleton table tracking indexer metadata (watermark, network parameters)
- **curvy_pending_note**: Position-keyed pending-note announcements used for local ownership scanning
- **curvy_committed_note**: Non-padding committed notes with dense notes-tree leaf indices
- **curvy_committed_nullifier**: Non-padding nullifiers with independent dense indices
- **curvy_sync_checkpoint**: Versioned notes-tree frontier and synchronization watermark
- **curvy_shard_root**: Completed notes-tree shard roots for compact wallet bootstrap

**Logs Tables** (for fast sync and reorg handling):

- **log**: Raw blockchain logs with full event data
- **log_status**: Processing status and checksums for each log
- **log_topic_info**: Event signature tracking for filter generation

**Database Views** (for efficient current-state access):

- **account_current**: Returns one row per account with the latest `account_state`, using a position-ordered correlated lookup
- **channel_current**: Returns one row per channel with the latest `channel_state`, using the same lookup pattern

These views shift the "latest state" selection logic into the database engine, replacing application-level `ORDER BY ... LIMIT 1`
subqueries. They simplify query code and enable the database to optimize current-state retrieval internally.

View models can be converted into corresponding `*_state::Model` types via `From` trait implementations, allowing seamless reuse of existing
state-handling code paths.

**Database Architecture Modes**:

The system supports two database configurations:

**Single Database (PostgreSQL)**: All tables reside in a single PostgreSQL database. This provides simpler management, better transaction
support across tables, and MVCC-based concurrency control for high read/write throughput.

**Dual Database (SQLite)**: Splits into Index DB (accounts, channels, balances) and Logs DB (raw blockchain logs). During fast sync, the
logs tables are repopulated from the imported `hopr_logs.sql` snapshot before derived state is rebuilt, and separation reduces write lock
contention in SQLite's locking model.

**Key Design Patterns**:

- **Event Sourcing**: State tables maintain complete version history with position-based ordering
- **Temporal Queries**: Query state at any historical point using position coordinates
- **Lookup Indexes**: State history indexes support both latest-state resolution and common identity predicates such as Safe-address filters
- **Optimistic Locking**: Position-based unique constraints prevent duplicate event processing
- **Binary Storage**: Large integers stored as binary to preserve full precision across language boundaries
- **Watermark Pattern**: Tracks exact last processed position for reliable resume after restarts

**SeaORM Integration**: The database layer uses SeaORM for type-safe database access with auto-generated entity models, migration
management, and connection pooling. The trait-based design allows transaction-agnostic APIs.

**Connection Pools**: On PostgreSQL one process holds two pools: one for the indexer and everything else that writes chain state, and one
for the queries and subscriptions of the API server. They are sized independently, so a burst of queries or subscriptions can exhaust only
the API pool and never takes a connection the indexer needs to keep up with the chain. Transaction submission and monitoring are the
exception: their Safe and channel lookups are short single-row reads through the indexer's pool. Each pool reports its role and host to
PostgreSQL as its application name, which makes its backends attributable. SQLite and in-memory databases keep a single shared set of
connections. The indexer repeats a failed read that precedes a block's writes a few times before it gives up, so a short database outage
does not end the process.

### 5. GraphQL API Server

**Responsibilities**:

- Expose indexed blockchain data via GraphQL queries
- Support real-time updates via Server-Sent Events (SSE) subscriptions
- Handle transaction submission in three distinct modes
- Provide health checks and optional GraphQL Playground
- Maintain SSE subscriptions with periodic keep-alive events to prevent idle timeouts

**API Architecture**:

```text
┌─────────────────────────────────────────────────┐
│              Axum HTTP Server                    │
│  ┌─────────────────────────────────────────┐   │
│  │  Middleware Stack                        │   │
│  │  - CORS (configurable origins)           │   │
│  │  - Zstandard Compression (>1KB, non-SSE) │   │
│  │  - Tracing (HTTP request logging)        │   │
│  └─────────────────────────────────────────┘   │
│                    │                             │
│        ┌──────────┴──────────┐                 │
│        ▼                      ▼                 │
│  ┌──────────┐         ┌──────────────┐         │
│  │  Query   │         │ Subscription │         │
│  │  Root    │         │  Root (SSE)  │         │
│  └──────────┘         └──────────────┘         │
│        │                      │                 │
│        ▼                      ▼                 │
│  ┌─────────────────────────────────┐           │
│  │    async-graphql Schema         │           │
│  │  - QueryRoot                    │           │
│  │  - MutationRoot                 │           │
│  │  - SubscriptionRoot             │           │
│  └─────────────────────────────────┘           │
└─────────────────────────────────────────────────┘
```

**GraphQL Schema Structure**:

The generated schema reference lives in `design/target-api-schema.graphql`. The `export-target-api-schema` recipe regenerates it directly
from the implemented API surface.

The schema is organized into three root types following GraphQL best practices:

**Query Operations**:

- Account queries with required filtering to prevent excessive data exposure
- Channel queries with identity-based filters
- Safe contract queries by address or chain key (owner)
- Balance queries by address (works for any Ethereum address)
- Chain information and network parameters
- Service registry queries: entries with mandatory filtering, an entry count, the service type configuration, and the registry-wide
  configuration
- Transaction status queries by UUID
- Health check and version endpoints

**Mutation Operations**: Three transaction submission modes with different guarantees:

- Fire-and-forget: Returns transaction hash immediately, no tracking
- Async: Returns UUID for status tracking, background monitoring
- Sync: Waits for the configured or requested number of confirmations before returning

**Subscription Operations** (via SSE):

- Account updates: Real-time changes to account balances and Safe linking
- Channel updates: Real-time changes to payment channel states
- Safe deployments: Real-time notifications when new Safe contracts are deployed
- Safe allowance: current wxHOPR allowance of a Safe to Channels (read from the chain), then each approved change
- Network topology: Opened channel graph updates for routing decisions, resumable from a cursor
- Service registry updates: snapshot-first streams of entries, service types and registry-wide configuration followed by live changes
- Transaction updates: Status changes for submitted transactions
- Curvy events: Historical-to-live streams for pending notes, committed notes, and committed nullifiers

Registry entry queries use bounded cursor pages pinned to the first page's indexer watermark, including unfiltered enumeration. Entry
subscriptions capture that same kind of watermark while registering their event receivers, page through the matching historical snapshot,
and then stream later changes. Service-type and registry-wide configuration subscriptions likewise emit complete current state before live
changes. Broadcast overflow ends the server stream; the client reconnects and receives a fresh snapshot, turning possible silent loss into a
deterministic resynchronization.

The opened channel graph subscription is resumable. Every entry it sends after the snapshot, and the last snapshot entry, carries a cursor:
the chain position of the channel state it describes. A client that reconnects passes its last cursor and receives, instead of the snapshot
of open channels, the latest state of every channel that changed after that position, closed channels included and oldest change first,
followed by live changes. Channel state history is append-only (reorganizations add correcting states at a later position), so a cursor
stays valid. This keeps a client from missing a closure while it was disconnected, which a snapshot of open channels cannot show.

**Error Handling**: Uses GraphQL union types to return domain-specific error types (InvalidAddressError, ContractNotAllowedError, etc.)
alongside success types, providing structured error responses with codes and context.

**Compression Strategy**: Applies Zstandard compression selectively:

- Only for responses exceeding 1KB to avoid overhead on small payloads
- Excludes Server-Sent Events to preserve real-time streaming characteristics
- Uses balanced compression level to optimize CPU usage vs. bandwidth savings

### 6. RPC Operations Layer

**Responsibilities**:

- Abstract Ethereum RPC operations behind trait interfaces
- Implement rate limiting and retry logic with exponential backoff
- Provide block and log fetching optimized for indexer needs
- Execute smart contract calls for reading on-chain state
- Broadcast raw transactions to blockchain network

**Key Traits**:

- **HoprIndexerRpcOperations**: Indexer-specific operations including log streaming, block fetching with configurable ranges, filter
  management, and transaction sender retrieval for chain key extraction
- **HoprRpcOperations**: General HOPR contract operations including balance queries, allowance checks, and network parameter reads

**Transaction Sender Retrieval**: The `get_transaction_sender()` operation retrieves the sender address (chain key) from a transaction hash.
This is used during Safe deployment tracking to identify the owner's chain key. The operation is cryptographically secure because
transaction signatures are verified by Ethereum consensus—only successfully mined transactions can be queried, and the sender address is
recovered from the transaction's ECDSA signature by the blockchain itself.

**Configuration Parameters**: The RPC layer is configured with network-specific parameters including chain ID, contract addresses, expected
block time for polling intervals, transaction polling configuration, the confirmation rule and depth, and a maximum block range ceiling for
log fetching.

**Adaptive Log Range Discovery**: The configured log block range is a ceiling, not a fixed request size. The RPC layer treats real
`eth_getLogs` requests as observations: it starts with the ceiling, records successful ranges, records rejected ranges, and uses binary
search to converge on the largest working range. Endpoints report oversized ranges in many ways (dedicated error codes, HTTP 413, gateway
timeouts, generic server errors), so a failed multi-block request is treated as a rejection and retried with a smaller range instead of
failing the indexer when it used the full current range or was larger than any range known to work. A failed smaller request within the
proven range, such as one near the chain head, is first retried unchanged: if it succeeds, the failure was transient and the range is kept;
if it fails again, it is treated as a rejection. Either way the indexer's failure handling is not involved. A failure that persists down to
a single block indicates an outage and restarts the discovery from the ceiling instead of leaving the range at a single block. Once a stable
range is found, it is reused continuously. If the endpoint later rejects that stable range, for example because a region of the chain
contains many logs, the previous result is discarded and the same request-driven search moves downward again. A stable range below the
configured ceiling is periodically probed upward again, keeping it as the known-good lower bound, so the range recovers after a dense region
or a transient failure. If even single-block log requests are rejected with a range limit error, the RPC layer uses single-block mode until
the next upward probe and surfaces the underlying RPC error while warning that this mode is very slow.

**Retry Strategy**: Implements exponential backoff with jitter for transient failures, distinguishes between retryable errors (network, rate
limit) and non-retryable errors (invalid transaction), and respects rate limits through request throttling.

### 7. Transaction Submission System

**Components**:

**TransactionPolicy**: Gates which raw transactions may be submitted. The allow-set is derived from the network's contract addresses
(rotsee, jura, anvil-localhost, ...) — a property of the network, not operator configuration. The stand-alone `blokli-tx` crate decodes each
transaction, recovers the sender, and unwraps Safe-module `execTransactionFromModule` calls so the inner call is what gets authorized; a
module delegate call into the canonical Gnosis Safe `MultiSend` singleton is unpacked and each batched call validated individually. A
transaction passes only if every effective `(contract, selector)` pair is in the set. Contract creation, any other delegate call, and
unsupported transaction types are always rejected.

Two relayable operations have no such pair. Node deregistration targets the node's own Safe management module, whose address is per-node, so
its selector is matched on any target. A native xDAI transfer carries no calldata, so value transfers are permitted for any recipient —
which does not make those recipients allowed contracts, since anything carrying a selector is still matched normally. Both rest on the same
trust assumption as module unwrapping: the filter cannot verify which addresses are genuine node modules.

On Gnosis Chain the set also carries CoW Protocol's ETH-flow contract (`createOrder`, `invalidateOrder`) at its canonical address, and xHOPR
`transferAndCall` on every network that has an xHOPR token. Together with the token `transfer` these let a node buy wxHOPR with its xDAI:
place the order, wrap the xHOPR it receives, forward the wxHOPR to its Safe. The order carries the xDAI as transaction value, which the
filter does not inspect. Nor does it inspect the `transferAndCall` arguments: as with `transfer` on the same token, a node can send its own
xHOPR to any receiver, not only the wrapper.

The standalone API server derives the same allow-set. With no contracts configured it relays nothing rather than failing open.

**TransactionExecutor**: Provides three submission modes with different guarantees:

1. **Fire-and-forget Mode**: Submits transaction and returns hash immediately. No tracking or confirmation monitoring. Lowest latency,
   suitable for non-critical operations.

2. **Async Mode**: Submits transaction, stores record with generated UUID, returns immediately. Background monitor tracks confirmation.
   Suitable for most applications needing status tracking.

3. **Sync Mode**: Submits a transaction and waits before it returns. It waits until the current confirmation height of the chain tip tracker
   reaches the receipt block. As an alternative, the caller can request a number of blocks. In that count, the inclusion block is the first
   block. Without an explicit depth, sync mode uses the same confirmation rule as the indexer. Thus callers get the same latency gain. The
   sync call and the indexer share that rule, but this is not an end-to-end guarantee against reorganization. The wait restarts only when
   the height falls below the receipt block or becomes unknown. A drop that stays at or above the receipt block does not restart it. The
   wait reads the receipt again at each poll interval. Thus, if a reorganization moves the transaction to another block, the wait follows
   the new inclusion block. If a receipt lookup fails temporarily, the wait retries it until the confirmation deadline. It does not report
   the accepted transaction as failed. In a mode other than finalized, a later reorganization can still invalidate a block that the rule
   confirmed.

**TransactionStore**: In-memory storage using concurrent hash map (DashMap) for thread-safe access. Tracks transaction records with UUID
identifiers, maintains status lifecycle, and provides query interface for GraphQL resolvers.

**TransactionMonitor**: Background process continuously monitoring pending transactions with bounded concurrent receipt checks. For Safe
transactions, it requires a decoded inner execution outcome before publishing a terminal update; failures or timeouts remain non-terminal
and are retried. Optional revert-reason tracing is bounded separately. Status updates are published to the subscription event bus.

**Transaction Lifecycle States**:

```text
PENDING → Initial state after validation
SUBMITTED → Transaction sent to blockchain
CONFIRMED → Transaction included and confirmed
REVERTED → Transaction executed but reverted on-chain
TIMEOUT → Transaction not mined within timeout window
VALIDATION_FAILED → Pre-submission validation failed
SUBMISSION_FAILED → RPC submission failed
```

### 8. IndexerState - Event Coordination

**Responsibilities**:

- Coordinate block processing with GraphQL subscription setup
- Prevent race conditions through watermark synchronization
- Broadcast events to multiple subscribers efficiently
- Signal shutdown to all components

**Architecture Components**:

- **event_bus**: Broadcast channel distributing IndexerEvent messages to all active subscriptions
- **shutdown_signal**: Broadcast channel for coordinating graceful shutdown
- **watermark_lock**: Read-write lock synchronizing event emission with subscription setup

**Synchronization Pattern**:

The IndexerState implements a critical synchronization mechanism preventing race conditions in the subscription model:

**Block Processing Phase** (write lock): The indexer acquires write lock before processing any block. While holding lock, it processes all
events in the block, updates database with new state, and broadcasts events to event_bus. The write lock ensures no subscriptions can be
created during this window.

**Subscription Setup Phase** (read lock): When a GraphQL subscription starts, it acquires read lock. While holding lock, it reads current
watermark from database and subscribes to event_bus. The read lock allows multiple concurrent subscriptions but blocks block processing,
guaranteeing no events are emitted between reading watermark and subscribing.

**Guarantee**: No events can be missed between reading the watermark and subscribing to the event bus, ensuring complete event delivery to
all subscriptions.

**Bounded Reads**: Block processing waits for every holder of the read lock, so a database read made while holding it is bounded in time. A
read that cannot complete, for instance because no connection is free, fails the request instead of holding up the indexer.

**Reorganization Epoch**: The IndexerState counts the reorganizations it has signaled. The indexer returns to block numbers it has already
indexed when it handles one, so a block number alone does not identify a state of the index; the block together with the epoch does.

**Event Types**: The event bus carries structured variants for account, channel, balance, Safe, ticket, transaction, and Curvy changes.
Curvy variants contain one normalized non-padding note or nullifier and its complete chain position. Subscribers select the variants
relevant to their query parameters.

### 9. Transaction Store Architecture

**Purpose**:

The transaction store provides in-memory tracking of blockchain transactions submitted through the GraphQL API, enabling real-time status
monitoring via subscriptions.

**Design Principles**:

1. **Ephemeral State**: Transaction records exist only during server runtime
2. **Immediate Notifications**: Status updates broadcast to subscribers immediately
3. **Event-Driven with Reconciliation**: Subscriptions use the event bus for immediate updates and periodically reconcile against the
   in-memory store so a dropped notification cannot leave a stream stale
4. **Thread-Safe**: Lock-free concurrent access using `DashMap`

**Data Flow**:

```text
GraphQL Mutation (send_transaction)
  ↓
Insert into TransactionStore
  ↓
Broadcast to RPC Provider
  ↓
Wait for Receipt (async/sync modes)
  ↓
Update Status in Store
  ↓
Broadcast StatusUpdated Event
  ↓
GraphQL Subscription Receives Update
```

**Event Bus Architecture**:

- **Channel**: `async_broadcast` with configurable capacity (default: 100)
- **Overflow Strategy**: Set to `true` - slow subscribers miss old events
- **Event Types**: `TransactionEvent::StatusUpdated` with delta fields
- **Subscriber Pattern**: Fresh receivers avoid backlog
- **Recovery**: Overflow and periodic reconciliation re-read the authoritative in-memory record

**Transaction Lifecycle**:

1. **Pending**: Transaction created, awaiting submission
2. **Submitted**: Sent to blockchain, awaiting confirmation
3. **Confirmed**: Receipt received with success status
4. **Reverted**: Receipt received with failure status
5. **Timeout**: No receipt within configured window
6. **ValidationFailed**: Pre-submission validation failed
7. **SubmissionFailed**: RPC submission failed

**Memory Considerations**:

- **Raw Transaction Data**: Stored as `Vec<u8>` (not cloned in events)
- **Event Payload**: Only delta fields (status, error_message, timestamps)
- **Capacity**: Unbounded `DashMap` - grows with active transactions
- **Cleanup**: Manual cleanup required (no automatic expiration)

**Limitations**:

- No persistence across restarts
- No historical query support beyond current session
- Requires manual cleanup of old transactions
- Event overflow can delay updates until the subscription reconciles with the store
- Async transaction IDs are local to one process, so transaction submission and tracking require the same running API instance

**Future Considerations**:

- Add configurable event bus capacity in settings
- Implement automatic transaction cleanup (TTL)
- Consider WAL for crash recovery if persistence becomes required

## User Flows

### Flow 1: Query Account Information

This flow demonstrates a synchronous database query for account data with related entities:

```text
Client sends GraphQL query request
    ↓
API validates filter parameters (requires at least one identity filter)
    ↓
API validates address format if chain_key provided
    ↓
Database executes optimized join query:
    - Fetch account identity from account table
    - Look up latest account state via account_current view
    - Join hopr_balance and native_balance tables
    - Join announcement table for multiaddresses
    ↓
API assembles GraphQL Account response
    ↓
Client receives structured account data with all related entities
```

**Query Optimization Strategy**: The account query uses batch loading pattern with database queries to avoid N+1 problems while maintaining
flexibility. Current state is retrieved via the `account_current` view, which encapsulates the "latest by position" logic in the database
layer.

**Batched Chain Key Lookups**: A client can ask for many accounts in one request by repeating the account query once per chain key, and the
API resolves those lookups concurrently. Lookups that filter by chain key alone are therefore collected for a very short window and served
together, by one read of the accounts and one read of their announcements, whatever the number of lookups. The window spans requests, so
parallel requests that arrive together share a batch too. Nothing is cached between batches, so every lookup reads the current state. The
trade-offs: a lookup waits up to the length of the window, and a failed batch fails every lookup in it. Lookups that combine several filters
are not batched.

Channel lookups that filter by safe address alone are batched the same way: one read resolves the accounts of every safe in the batch, and
one read fetches the channels of all those accounts.

**Required Filters**: To prevent exposing entire account database, at least one identity filter (keyid, packet_key, or chain_key) must be
provided. This protects against excessive data exposure.

### Flow 2: Subscribe to Channel Updates

This flow demonstrates the two-phase subscription model with watermark synchronization:

```text
Client sends subscription request with Accept: text/event-stream header
    ↓
API recognizes subscription request (starts with "subscription" keyword)
    ↓
PHASE 1: Historical Snapshot
    ↓
API acquires IndexerState watermark read lock
    ↓
API reads current watermark position from chain_info table
    ↓
API subscribes to IndexerState event bus (while holding lock)
    ↓
API releases watermark lock
    ↓
API queries all matching channels at watermark position
    ↓
For each historical channel:
    - Load source and destination account details
    - Stream as SSE event to client (order is randomized)
    ↓
PHASE 2: Real-time Updates
    ↓
API listens to event bus for ChannelUpdated events
    ↓
On each event:
    - Query latest channel state from database
    - Load source and destination account details
    - Stream as SSE event to client
    ↓
Process continues until client disconnects or shutdown signal
```

**Two-Phase Guarantee**: Phase 1 delivers all historical data at watermark. Phase 2 delivers all changes after watermark. The watermark
synchronization prevents gaps or duplicates between phases.

**Phase 1 Ordering**: The historical snapshot emits entries in randomized order. Clients must not rely on any specific ordering of Phase 1
results. Reconnecting clients will receive entries in a different order each time.

**Snapshot Admission**: Loading a snapshot is the most expensive part of a subscription, and clients tend to subscribe together, for example
all at once after a restart. The number of snapshots loaded from the database at the same time is therefore limited by a configurable bound.
The bound is not enforced against the size of the API pool: the default is below it, the operator keeps it below so that queries always find
a free connection, and a setting at or above the pool size is warned about at startup. Further loads wait their turn. A Curvy history is
read in pages, and each page counts against the same limit only while it is loaded; its rows are handed to the client after the page load
has finished. A subscription that waits too long ends: one that loads its snapshot before the stream starts returns a timeout error, while
`channelUpdated`, `openedChannelGraphUpdated` and `accountUpdated` end their stream without an error payload. The timeout is logged and
counted in `blokli_errors_total`, and clients are expected to reconnect with jittered backoff.

**Shared Snapshots**: The unfiltered channel graph snapshot and the unfiltered account snapshot are loaded once per indexed watermark and
shared by every subscription that starts at that watermark, so a burst of such subscriptions costs one load rather than one per client. A
snapshot is identified by the reorganization epoch and the whole watermark (block, transaction and log index) it was read at. The number of
blocks whose indexed-block update failed after their writes completed is part of that identification too. That keeps a snapshot from being
served for a different point: after a reorganization the indexer reaches the same block number again with different content, and within a
block each later transaction or log can change it further. Each subscription still receives its entries in its own random order, followed by
every change after its own watermark. Filtered and resumed subscriptions load their own snapshot.

**SSE Streaming**: Server-Sent Events provide one-way streaming from server to client over HTTP. Each event is a JSON-encoded GraphQL
response. Periodic keep-alive events keep idle connections from timing out while the stream stays open.

### Flow 3: Submit Transaction (Async Mode)

This flow demonstrates asynchronous transaction submission with background monitoring:

```text
Client sends mutation with raw signed transaction (hex encoded)
    ↓
API decodes hex transaction to bytes
    ↓
TransactionPolicy validates transaction:
    - Decode transaction structure
    - Verify transaction format
    - Unwrap Safe-module and MultiSend calls
    - Check target contract against allow-set
    - Validate function selector against permitted operations
    ↓
TransactionExecutor async submission:
    - Generate UUID for transaction
    - Create TransactionRecord with PENDING status
    - Store record in TransactionStore
    - Submit raw transaction to blockchain RPC
    - Update record status to SUBMITTED
    - Return UUID to client
    ↓
Client receives transaction UUID and SUBMITTED status
    ↓
[Background: TransactionMonitor Process]
    ↓
Monitor polls TransactionStore for SUBMITTED transactions
    ↓
For each transaction:
    - Query blockchain for transaction receipt
    - Check confirmation depth
    - Update status: CONFIRMED, REVERTED, or keep SUBMITTED
    - Check timeout threshold
    - Broadcast status update to event bus
    ↓
Subscribed clients receive transactionUpdated events via SSE
```

**Async Benefits**: Client receives immediate response without waiting for blockchain confirmation. Transaction monitoring happens in
background. Status can be queried or streamed via subscription.

**Monitoring Strategy**: Background loop polls blockchain at configured interval (typically matching block time). Tracks confirmation depth
by comparing block numbers. Handles reverted transactions by checking receipt status.

### Flow 4: Real-time Network Topology

This flow demonstrates streaming network topology for routing decisions:

```text
Client subscribes to openedChannelGraphUpdated
    ↓
API executes watermark synchronization (acquire read lock)
    ↓
PHASE 1: Emit Historical Network Topology
    ↓
Query all channels with status = OPEN at watermark
    ↓
For each open channel:
    - Load source account details
    - Load destination account details
    - Create OpenedChannelsGraphEntry (directed edge)
    - Stream as SSE event (order is randomized)
    ↓
PHASE 2: Stream Topology Changes
    ↓
Listen to event bus for ChannelUpdated events
    ↓
On each event:
    - Query latest channel state
    - If channel status is OPEN:
        * Load source and destination accounts
        * Create OpenedChannelsGraphEntry
        * Stream as SSE event
    - If channel status is CLOSED or PENDINGTOCLOSE:
        * Do not emit (client removes edge)
    ↓
Client accumulates entries to build directed graph
```

**Graph Structure**: Each entry represents one directed edge (source → destination). Bidirectional channels require two separate entries
(A→B and B→A). Clients must accumulate entries to build complete topology.

**Update Semantics**: Entry emitted when channel opens or its properties change (balance, status). Entry no longer emitted when channel
closes. Client is responsible for graph maintenance logic.

## Data Flow Architecture

### Indexer → Database → API Flow

This diagram illustrates the complete data flow from blockchain to clients:

```text
Blockchain RPC
      │
      │ RPC calls: eth_getLogs, eth_getBlockByNumber
      │ Returns: blocks with transaction logs
      │
      ▼
┌─────────────────┐
│  Block Indexer  │
│  - Fetch blocks │  Streams blocks respecting the confirmed tip
│  - Decode logs  │  Applies filter sets for HOPR contracts
└─────────────────┘
      │
      │ SerializableLog (contract address, topics, data)
      │
      ▼
┌──────────────────────┐
│ ContractEventHandlers│
│ - Route by address   │  Dispatches to contract-specific handlers
│ - Decode events      │  Uses Alloy to decode log data to typed events
└──────────────────────┘
      │
      │ Typed events (Announcement, ChannelOpened, Transfer, etc.)
      │
      ▼
┌──────────────────────┐
│  Database Operations │
│  - BEGIN transaction │  Atomic update with position tracking
│  - INSERT/UPDATE     │  Applies event to appropriate state tables
│  - COMMIT            │  Persists all changes atomically
└──────────────────────┘
      │
      │ Database updated with new state
      │
      ▼
┌──────────────────────┐
│   IndexerState       │
│ - Broadcast events   │  Publishes to all active subscriptions
└──────────────────────┘
      │
      │ IndexerEvent (AccountUpdated, ChannelUpdated, BalanceUpdated, SafeDeployed)
      │
      ▼
┌──────────────────────┐
│ GraphQL Subscribers  │
│ - Receive events     │  Filters events by subscription parameters
│ - Query fresh data   │  Fetches updated state from database
│ - Send via SSE       │  Streams formatted response to client
└──────────────────────┘
      │
      │ Server-Sent Events (text/event-stream)
      │
      ▼
   Clients
```

**Key Characteristics**:

- **Atomic Updates**: Database transaction ensures consistency between related tables
- **Event Sourcing**: Historical state preserved through version history
- **Position Tracking**: Every state change tagged with (block, tx_index, log_index)
- **Fan-out Pattern**: Single database update triggers multiple subscription notifications
- **Batch Loading**: Account lookups for channels use batch-fetch with HashMap to avoid N+1 query patterns

### Historical Sync Phases

Historical catch-up uses a phased strategy instead of a single monolithic filter set.

**Phase 1: Discovery**

- The indexer fetches historical logs only for the static HOPR contracts needed to discover Safe contracts and node registrations.
- Safe-address filters are intentionally excluded during this pass.
- New Safes found during historical sync are recorded in the database, but do not trigger live filter refreshes yet.

**Phase 2: Continuous Mode**

- Historical phase finalization updates log checksums and advances the persisted indexer position, then the indexer switches to continuous
  streaming mode.
- Continuous mode combines the static HOPR contract filters with the current Safe-address filters.
- At the switch, owners and threshold of all known Safes are read from the chain (pinned at the last processed block) while the stream
  already runs.
- When a new Safe is discovered in continuous mode, its owners and threshold are read pinned at the discovery block, then the active Safe
  filter set is refreshed from the next block onward.

Historical sync therefore only discovers Safes and never scans Safe logs.

### Transaction Submission Flow

This diagram illustrates outbound transaction flow from clients to blockchain:

```text
Client
  │
  │ Raw signed transaction (hex encoded)
  │ GraphQL mutation: sendTransaction/Async/Sync
  │
  ▼
┌──────────────────────┐
│ GraphQL Mutation     │
│ - Parse input        │  Validates GraphQL request structure
│ - Decode hex         │  Converts hex string to byte array
└──────────────────────┘
  │
  ▼
┌──────────────────────┐
│ TransactionPolicy    │
│ - Decode transaction │  Parses RLP-encoded transaction structure
│ - Unwrap module call │  Resolves the effective call(s) behind a Safe module payload
│ - Verify allow-set   │  Checks target contract against the network allow-set
│ - Check selector     │  Validates function call is permitted
└──────────────────────┘
  │
  │ Validation passed
  │
  ▼
┌──────────────────────┐
│ TransactionExecutor  │
│ - Store (if tracked) │  Creates record in TransactionStore (async/sync)
│ - Submit to RPC      │  Calls eth_sendRawTransaction
└──────────────────────┘
  │
  │ eth_sendRawTransaction call
  │
  ▼
┌──────────────────────┐
│   RPC Client         │
│ - Rate limiting      │  Respects configured requests per second
│ - Retry logic        │  Handles transient failures with backoff
│ - Error handling     │  Distinguishes retryable vs permanent errors
└──────────────────────┘
  │
  │ JSON-RPC over HTTP/HTTPS
  │
  ▼
Blockchain Network
  │
  │ Transaction enters mempool
  │ Mined in block
  │ Confirmations accumulate
  │
  ▼
┌──────────────────────┐
│ TransactionMonitor   │
│ - Poll receipts      │  Background loop queries transaction status
│ - Update status      │  Updates record as confirmations arrive
│ - Emit events        │  Broadcasts status changes to subscribers
│ - Handle timeouts    │  Marks transactions that don't mine in time
└──────────────────────┘
  │
  │ Status updates via event bus
  │
  ▼
Subscribed Clients
```

**Security Layers**:

1. **Format Validation**: Ensures transaction is properly structured RLP
2. **Allowlist Check**: Only permits transactions to whitelisted HOPR contracts
3. **Selector Validation**: Only permits calls to approved function selectors
4. **Rate Limiting**: Prevents flooding RPC endpoint or blockchain network

### Safe Contract Deployment Tracking

This flow demonstrates how Safe contract deployments are indexed with module and owner information:

```text
Blockchain emits NewHoprNodeStakeModuleForSafe event
    ↓
Indexer receives log from RPC provider
    ↓
StakeFactory handler processes event:
    - Extracts Safe address from event
    - Extracts module address from event
    - Calls get_transaction_sender(tx_hash) via RPC
    ↓
RPC provider returns transaction sender (chain_key/owner)
    - Sender extracted from tx.inner.signer()
    - Cryptographically verified by Ethereum consensus
    ↓
Database operations:
    - Check if Safe already exists (idempotency)
    - Insert into hopr_safe_contract table:
        * Safe address
        * Module address
        * Chain key (owner)
        * Event position (block, tx_index, log_index)
    ↓
Publish SafeDeployed event to IndexerState event bus (for a Safe discovered while synced, only once its first
owner snapshot is stored, so subscribers see the owners and threshold)
    ↓
GraphQL safeDeployed subscription receives event:
    - Queries database for full Safe details
    - Streams to subscribed clients via SSE
```

**Query Access Patterns**:

Clients can query Safe contracts through three methods:

1. **By Safe Address**: `safe(address: "0x...")` - Direct lookup by Safe contract address
2. **By Chain Key**: `safeByChainKey(chainKey: "0x...")` - Find Safe by owner's address
3. **List All**: `safes()` - Retrieve all indexed Safe contracts
4. **Ticket Redemption Attempt Aggregates**: `ticketRedemptionStats(filter: {safeAddress, nodeAddress})` - Retrieve total redeemed and
   failed redemption amounts and counts for the selected Safe and/or node

Successful ticket redemptions update a dedicated aggregate table keyed by `(safe_address, node_address)` during `ChannelBalanceDecreased`
processing. The rejection counters and amounts (`rejectionCount`, `rejectedAmount`) are deprecated: the indexer no longer subscribes to
`ExecutionFromModuleFailure` (it required one `eth_getTransactionByHash` call per event), so they stay at 0 for newly built indexes. Values
written by earlier versions remain in existing databases. Query behavior is:

- safe-only filter aggregates all rows for that safe
- node-only filter aggregates all rows for that node
- safe+node filter returns the single matching pair row

**Idempotency Guarantee**:

The unique constraint on `(deployed_block, deployed_tx_index, deployed_log_index)` ensures that processing the same event multiple times
(due to retries or reorgs) will not create duplicate Safe entries.

**Safe Contract Event Indexing**:

Safe owners and threshold are not rebuilt from Safe logs. Historical sync only discovers Safes (stake factory, node-safe registry, v3 CSV
preseed) and requests no Safe event topics.

- At every switch to continuous mode (including each restart) the indexer lists the Safes without a snapshot at the last processed block and
  hands them to a background refresh task. The task only performs RPC reads (batched through Multicall3 where deployed, otherwise bounded
  concurrent calls; bounded batch size and concurrency; pinned at the latest processed block and re-pinned on pruned-state errors) and sends
  the results to the indexing loop, which stores them between blocks. The task never touches the database.
- Block processing never calls the RPC node while its database transaction is open. A Safe discovered live, and an owner or threshold event
  of a Safe without a snapshot, only report the Safe and the block to the refresh task; the event is skipped, and the task reads the Safe
  pinned at or above that block.
- A Safe that cannot be read (or whose result cannot be stored) is retried with backoff for the life of the indexer, on its own so a
  gas-burning contract cannot fail the Safes it was batched with, with a long-tail interval for Safes that keep failing. The refresh task is
  restarted (bounded) if it panics, and the indexer fails like for any other unrecoverable background failure if it cannot be kept alive.
  The gauge `blokli_indexer_safe_owner_snapshots_pending` counts the Safes whose snapshot has been requested and not stored yet.
- A read pinned before an owner or threshold event that has been processed since is dropped and re-read at a newer block, and a stored
  snapshot is never replaced by an older one.
- In continuous mode the indexer subscribes to `SafeSetup`, `AddedOwner`, `RemovedOwner` and `ChangedThreshold` through address-scoped
  filters built from the indexed Safe contracts. Unknown Safe addresses are not streamed globally.
- When a Safe becomes known while live, owners and threshold are read pinned at the discovery block and the Safe filter set is refreshed.
- `hopr_safe_contract_state.owners_synced_block` is the block the snapshot is pinned at. Live owner and threshold events at or below it are
  ignored; events above it are applied.

Current state tables:

- `hopr_safe_owner_state` holds one row per `(safe, owner)` with a position guard (older events are ignored). Removed owners stay as
  `is_current_owner = false` so a replayed `AddedOwner` cannot revive them. `safe_owner_current` exposes the current owner set.
- `hopr_safe_threshold_state` holds one row per Safe with the same guard, and `safe_threshold_current` exposes it.

Reorgs do not revert owner and threshold rows written from orphaned blocks. The next snapshot refresh (next start) corrects them.

### Subscription Event Bus

Blokli provides real-time GraphQL subscriptions using an in-memory event bus architecture. All subscriptions use the same unified mechanism
for consistency and simplicity.

**Event Bus Architecture**:

```text
Indexer Handler
    ↓
Process blockchain log
    ↓
Update database (transaction committed)
    ↓
Publish IndexerEvent to event bus
    ↓
IndexerState broadcasts to all subscribers
    ↓
GraphQL subscriptions receive event
    ↓
Filter and emit to matching clients via SSE
```

**Event Types**:

Indexer handlers publish structured events containing complete data to avoid N+1 database queries:

| Event Type                | Published When                        | Payload                       | Subscribers                 |
| ------------------------- | ------------------------------------- | ----------------------------- | --------------------------- |
| `AccountUpdated`          | Account state changes                 | Full Account object           | `accountUpdated`            |
| `ChannelUpdated`          | Channel opened/closed/balance changes | Full Channel object           | `openedChannelGraphUpdated` |
| `KeyBindingFeeUpdated`    | Protocol fee parameter changes        | Fee amount (TokenValueString) | `keyBindingFeeUpdated`      |
| `SafeDeployed`            | New safe contract deployed            | Safe address                  | `safeDeployed`              |
| `TicketParametersUpdated` | Ticket price/probability changes      | Full TicketParameters object  | `ticketParametersUpdated`   |
| `CurvyPendingNote`        | Curvy pending-note announcement       | One normalized note item      | `curvyPendingNote`          |
| `CurvyCommittedNote`      | Curvy note commitment                 | Note and dense leaf index     | `curvyCommittedNote`        |
| `CurvyCommittedNullifier` | Curvy nullifier commitment            | Nullifier and dense index     | `curvyCommittedNullifier`   |

**Two-Phase Subscription Pattern**:

All event bus subscriptions follow a consistent pattern to prevent data loss:

```text
Client subscribes
    ↓
Phase 1: Capture watermark and subscribe to event bus
    - Read current IndexerState position (watermark)
    - Subscribe to event channel (buffered)
    - Subscribe to shutdown channel (reorg detection)
    ↓
Phase 2: Emit historical snapshot
    - Query database for current state at watermark
    - Emit initial values to client
    ↓
Phase 3: Stream real-time updates
    - Receive events from event bus
    - Filter for relevant events
    - Deduplicate (compare to last emitted value)
    - Emit updates to client via SSE
```

**Synchronization Guarantee**:

The IndexerState uses an RwLock to ensure no events are missed between the snapshot and subscription:

1. Acquire read lock
2. Capture watermark (last indexed block/tx/log)
3. Subscribe to event channels
4. Release read lock

Curvy event positions retain the raw block, transaction, log, and array-item coordinates. Zero-padded contract array slots are not emitted,
but their raw item positions are preserved, so ordering stays identical to chain ordering. Historical queries accept the full position as an
exclusive cursor. Subscriptions accept a lower block bound; clients that resume within a block compare full positions locally to discard
already-processed items. Committed non-zero notes also carry a separate dense leaf index, which clients must never derive from the raw item
position.

While processing each committed-note log, the indexer transactionally appends its non-zero notes to the depth-30 Poseidon frontier and
stores the leaves, the compact frontier checkpoint and root, and any completed level-14 (16,384-leaf) shard root. This state is global and
key-independent: ownership detection and witness construction remain local to the node. Reorg handling deletes Curvy leaves, checkpoints,
and shard roots from the first affected block before subscriptions are terminated and resumed against canonical state.

Historical and live items use the same normalized event representation. Event-bus overflow or a reorganization terminates the stream so a
client can reconnect from its last processed position instead of accepting silent loss. Events published during watermark capture are
buffered in the channel.

**Overflow Handling**:

Event channels use `async-broadcast` with bounded capacity so slow consumers do not block producers. When a subscriber falls behind, the
server ends its stream. The client reconnects to receive a fresh snapshot or resume from its last processed position, avoiding silent loss
of updates.

**Reorg Safety**:

When a blockchain reorganization is detected:

1. IndexerState publishes shutdown signal
2. All active subscriptions receive the signal
3. Subscriptions terminate gracefully
4. Clients must reconnect after reorg completes

**Scalability Benefits**:

- **In-memory pub/sub**: No database overhead for notifications
- **Complete event data**: No N+1 queries in subscriptions
- **Consistent pattern**: Same two-phase approach across all subscriptions
- **Testable**: Easy to mock events for testing
- **Database agnostic**: Works identically with PostgreSQL and SQLite

**Implementation Details**:

- Event Bus: `chain/indexer/src/state.rs::IndexerState`
- Event Types: `chain/indexer/src/state.rs::IndexerEvent`
- Subscriptions: `api/src/subscription.rs`
- Watermark Helper: `api/src/subscription.rs::capture_watermark_synchronized`

## Deployment Architectures

### Architecture 1: Unified Deployment

Single process running both indexer and API server:

```text
┌─────────────────────────────────────┐
│           bloklid Process            │
│  ┌──────────────┐  ┌──────────────┐ │
│  │   Indexer    │  │  API Server  │ │
│  │              │  │  (embedded)  │ │
│  │  - RPC calls │  │  - Queries   │ │
│  │  - Events    │  │  - Mutations │ │
│  │  - Storage   │  │  - Subscr.   │ │
│  └──────────────┘  └──────────────┘ │
└─────────────────────────────────────┘
           │                  │
           │                  │
           ▼                  ▼
    ┌──────────────┐   ┌──────────┐
    │  Blockchain  │   │  Clients │
    │  RPC         │   │  (HTTP)  │
    └──────────────┘   └──────────┘
           │
           ▼
    ┌──────────────┐
    │  PostgreSQL  │
    │  Database    │
    └──────────────┘
```

**Use Cases**:

- Development and testing environments
- Small-scale production deployments
- Single-server infrastructure
- Simplified operations and monitoring

**Advantages**:

- Single process to manage and monitor
- Shared database connection pool
- Minimal operational complexity
- Direct event bus communication

**Considerations**:

- API and indexer share CPU resources
- Cannot scale components independently
- Single point of failure

### Architecture 2: Separated Deployment

Independent processes for indexer and API with horizontal scaling capability:

```text
┌─────────────────┐        ┌─────────────────┐
│  bloklid        │        │  blokli-api     │ (multiple instances)
│  (indexer only) │        │  (standalone)   │
│                 │        │                 │
│  - RPC polling  │        │  - Queries      │
│  - Event proc.  │        │  - Mutations    │
│  - DB writes    │        │  - Subscr.      │
└─────────────────┘        └─────────────────┘
         │                          │
         │                          │
         ▼                          │
┌─────────────────┐                │
│  Blockchain RPC │                │
└─────────────────┘                │
         │                          │
         │                          │
         ▼                          ▼
┌──────────────────────────────────────┐
│         PostgreSQL Database          │
│  - Index data (read/write)           │
│  - Logs data (write: indexer)        │
│  - Logs data (read: both)            │
└──────────────────────────────────────┘
         │                          │
         └──────────────────────────┘
                   │
                   ▼
              ┌──────────┐
              │  Clients │
              └──────────┘
```

**Use Cases**:

- Production environments requiring high availability
- Scaling API separately from indexer
- Load balancing across multiple API instances
- Independent component updates and restarts

**Advantages**:

- Horizontal scaling of API servers
- Indexer continues during API maintenance
- Independent resource allocation
- Better fault isolation

**Architecture Notes**:

- Indexer has exclusive write access to index tables
- API servers are read-only consumers
- All servers can read logs tables
- Database connection pooling per process
- Load balancer distributes client requests across API instances

**Scaling Considerations**:

- API instances are stateless and can scale horizontally
- Indexer is singleton due to sequential event processing requirement
- Database becomes potential bottleneck at high scale
- Consider read replicas for query scaling

### Architecture 3: Dual SQLite Development

Lightweight deployment using SQLite with separated databases:

```text
┌─────────────────────────────────────┐
│           bloklid Process            │
│  ┌──────────────┐  ┌──────────────┐ │
│  │   Indexer    │  │  API Server  │ │
│  └──────────────┘  └──────────────┘ │
└─────────────────────────────────────┘
           │                  │
           ▼                  ▼
    ┌────────────────────────────┐
    │  SQLite Index DB           │
    │  - accounts, channels      │
    │  - balances, chain_info    │
    │  - account_state, etc.     │
    └────────────────────────────┘
           │
           ▼
    ┌────────────────────────────┐
    │  SQLite Logs DB            │
    │  - log, log_status         │
    │  - log_topic_info          │
    │  - Raw blockchain data     │
    │  - Snapshot replaceable    │
    └────────────────────────────┘
```

**Use Cases**:

- Local development environments
- Testing and integration environments
- Embedded deployments with limited resources
- Quick prototyping and experimentation

**Advantages**:

- No external database server required
- Logs tables can be repopulated from an imported logs snapshot
- Fast sync imports raw logs and rebuilds derived state locally
- Reduced write lock contention through separation
- Simple backup and restore (file copy)

**Architectural Benefits**:

- Logs DB is write-heavy (append-only during normal operation)
- Index DB has mixed read/write pattern
- Separation prevents lock contention in SQLite's locking model
- Logs DB can be regenerated from blockchain if corrupted
- Index DB contains derived state and is more critical

**Limitations**:

- No concurrent writers (indexer must be singleton)
- Limited scalability compared to PostgreSQL
- No built-in replication or high availability
- File I/O can become bottleneck on slow storage

## Performance Characteristics

### Indexer Throughput

**Performance Factors**:

- RPC endpoint rate limits and response latency
- Database write throughput and transaction commit time
- Event handler processing complexity per event type
- Configured confirmation rule and depth

**Optimization Strategies**:

- **Fast Sync via Snapshots**: Reduces initial sync from hours to minutes by importing pre-indexed logs database
- **Adaptive Batch Log Fetching**: Configurable block range ceiling bounds RPC load while request-driven discovery learns the endpoint's
  current usable range
- **Dual Database Mode**: Separates high-volume log writes from indexed state reads (SQLite)
- **Async Event Processing**: Pipeline stages run concurrently where possible
- **Position-based Deduplication**: Prevents reprocessing same events after restart

**Typical Performance**: Initial sync speed depends heavily on RPC endpoint performance. Fast sync can reduce multi-hour syncs to under 30
minutes. Real-time indexing typically processes blocks within seconds of finality threshold.

### GraphQL API Performance

**Query Optimization**:

- Required filters prevent full table scans and accidental exposure of entire dataset
- Batch loading pattern for related entities reduces N+1 query problems
- Latest-state lookups at a watermark leverage indexed position columns
- Account aggregation uses optimized join strategy with four separate queries
- Database connection pooling amortizes connection overhead

**Subscription Efficiency**:

- Broadcast event bus provides efficient one-to-many distribution
- Watermark synchronization prevents redundant historical queries
- SSE keeps connections lightweight compared to WebSocket overhead
- Zstandard compression reduces bandwidth for large payloads
- Subscribers filter events client-side reducing database queries

**Compression Strategy**: Selective compression balances bandwidth savings with latency:

- Only responses exceeding 1KB threshold to avoid overhead on small payloads
- Excludes SSE responses to preserve real-time characteristics
- Balanced compression level optimizes CPU usage vs. compression ratio
- Significantly reduces bandwidth for large result sets (accounts with many announcements)

**Scalability Characteristics**: API servers are stateless and horizontally scalable. Subscription memory usage grows linearly with active
subscriber count. Database becomes bottleneck at high read volume (consider read replicas).

### Database Scaling

**PostgreSQL Characteristics**:

- Single database simplifies management and backup procedures
- MVCC provides excellent read/write concurrency without blocking
- Connection pooling shares expensive database connections
- Query planner optimizes complex joins automatically
- Supports read replicas for scaling query workload
- Better suited for production deployments with high concurrency

**SQLite Dual Database Characteristics**:

- Reduces lock contention by separating write-heavy logs from read-heavy index
- Logs tables can be repopulated from an imported `hopr_logs.sql` snapshot during fast sync
- Suitable for embedded deployments with limited resources
- Simple backup through file system copy operations
- No network overhead for database access
- Limited to single-writer concurrency model

**Scaling Strategies**:

- Index relevant columns for common query patterns
- Use read replicas for query scaling (PostgreSQL)
- Partition historical data if query performance degrades
- Consider time-series database for raw logs at massive scale
- Implement caching layer for frequently accessed data

## Security Considerations

### Transaction Submission Security

**Validation Layers**:

The transaction submission system implements defense-in-depth with multiple validation layers:

1. **Format Validation**: Verifies transaction is properly RLP-encoded with valid structure
2. **Contract Allowlist**: Only permits transactions targeting pre-approved HOPR contract addresses
3. **Function Selector Validation**: Validates that function call is among permitted operations
4. **Signature Validation**: Confirms transaction is properly signed (prevents malleability)

**Transaction Modes and Security Tradeoffs**:

- **Fire-and-forget**: No tracking means no status visibility; suitable for non-critical operations
- **Async**: Background monitoring provides visibility but requires trusted monitoring process
- **Sync**: Waits for confirmations providing highest certainty at cost of latency

**Rate Limiting Considerations**: Current implementation lacks rate limiting per client. Future enhancement should implement:

- Per-IP rate limiting for transaction submission
- Per-address rate limiting to prevent griefing
- Global rate limiting to protect RPC endpoint

### API Security

**Current Protections**:

- **CORS Configuration**: Configurable allowed origins prevent unauthorized cross-origin requests
- **Required Filters**: Query endpoints require identity filters preventing full dataset exposure
- **Input Validation**: All user-provided data validated before database access
- **Address Validation**: Ethereum addresses validated for proper format and checksum

**Attack Surface Considerations**:

- GraphQL introspection enabled by default (should disable in production)
- No query complexity limits (vulnerable to resource exhaustion)
- No query depth limits (vulnerable to nested query attacks)
- No authentication/authorization mechanism (all data publicly accessible)

**Future Security Enhancements**:

- Implement authentication layer (JWT, OAuth, API keys)
- Add authorization rules for sensitive operations
- Implement GraphQL query complexity analysis
- Add query depth limits
- Implement per-client rate limiting
- Consider query cost budgets per time window
- Add request logging and anomaly detection

### Database Security

**Data Integrity Protections**:

- **Reorg Handling**: Detects blockchain reorganizations and marks affected logs
- **Transaction Safety**: All state changes wrapped in database transactions
- **Position Constraints**: Unique constraints prevent duplicate event processing
- **Atomic Snapshot Import**: Logs table import and derived-state rebuild run within a single transaction

**Precision Preservation**: Large integers stored as binary to preserve full precision across language boundaries. GraphQL uses String type
for UInt64 values to avoid JavaScript Number precision loss.

**Backup and Recovery**: Event sourcing pattern enables point-in-time recovery. Complete state can be reconstructed from logs table. Regular
database backups essential for disaster recovery.

## Error Handling Strategy

### Indexer Error Handling

**Recoverable Errors**: These errors trigger retry logic without halting the indexer:

- RPC connection failures trigger exponential backoff retry
- Temporary database errors cause transaction rollback and retry
- Rate limit errors pause and retry after configured interval
- Log parsing errors skip event and log warning without halting

**Non-recoverable Errors**: These errors halt the indexer requiring operator intervention:

- Invalid chain configuration indicates misconfiguration requiring fix
- Database schema mismatch indicates migration needed
- Corrupted state beyond repair requires investigation
- Missing required contract addresses prevents operation

**Error Recovery Strategy**: Indexer maintains watermark position enabling exact resume after restart. Skipped events due to parsing errors
are logged for later analysis. Database transactions ensure partial processing never corrupts state.

### API Error Handling

**GraphQL Error Pattern**: Uses union types for expected errors providing structured error responses:

- Domain-specific error types (InvalidAddressError, ContractNotAllowedError)
- Consistent error code strings for programmatic handling
- Human-readable error messages for debugging
- Contextual information (invalid address value, contract address, etc.)

**Error Response Structure**: GraphQL union types allow returning either success type or specific error type. Clients use GraphQL fragments
to handle different response types. Errors include code field for programmatic handling and message field for display.

**Unexpected Error Handling**: Internal errors return generic GraphQL error without exposing implementation details. Errors are logged
server-side with full stack trace for debugging. Client receives safe error message without sensitive information.

## Future Architecture Considerations

### Scalability Roadmap

**Indexer Enhancements**:

- **Parallel Event Processing**: Process events from different contracts concurrently
- **Sharded Database**: Partition historical data by time period for query performance
- **Read Replicas**: Separate read and write workloads at database level
- **Multi-chain Support**: Index multiple blockchain networks simultaneously

**API Enhancements**:

- **Query Caching**: Implement Redis caching layer for frequently accessed data
- **DataLoader Pattern**: Batch and cache database queries within single request
- **Persisted Queries**: Pre-register queries reducing parsing overhead
- **CDN Integration**: Cache static GraphQL schema and playground assets

### Feature Extension Roadmap

**Indexer Features**:

- **Multi-chain Indexing**: Support multiple blockchain networks with separate configurations
- **Advanced Reorg Handling**: Handle deeper reorganizations with state rollback
- **Event Replay**: Debug tool to replay historical events for testing
- **Snapshot Generation**: Create logs database snapshots for distribution

**API Features**:

- **Pagination**: Implement cursor-based pagination for large result sets
- **Advanced Filtering**: Support date ranges, complex conditions, sorting
- **Aggregation Queries**: Provide statistics, summaries, and analytical queries
- **WebSocket Subscriptions**: Alternative to SSE for bidirectional communication
- **Batch Queries**: Process multiple operations in single request

### Monitoring and Observability

**Metrics** (Prometheus integration): Key metrics for operational visibility:

- Indexer current block height and sync progress percentage
- Event processing counters by contract type
- API request rate, latency distribution, and error rate
- Database query performance and connection pool utilization
- Subscription count and event fan-out rate

**Distributed Tracing**: Implement distributed tracing to track requests across components:

- Request ID propagation from API through database queries
- Trace indexer pipeline from RPC fetch through event broadcast
- Identify performance bottlenecks in complex operations
- Correlate errors across component boundaries

**Structured Logging**: Enhanced logging for operational insights:

- JSON-formatted logs for machine parsing
- Consistent log levels across components (trace, debug, info, warn, error)
- Error aggregation and alerting
- Query performance logging with execution plans

**Health Checks**: Kubernetes-compatible health endpoints for operational monitoring:

- `/healthz` - Liveness probe: minimal check that process is alive, returns version and status
- `/readyz` - Readiness probe: comprehensive check for service readiness with:
  - Database connectivity (queries chain_info table)
  - RPC endpoint availability (fetches current block number)
  - Indexer lag calculation (blocks behind chain head, configurable threshold default: 10 blocks)
- `/metrics` - Prometheus text endpoint exposing the service's `blokli_*` metrics

Health check configuration:

- `max_indexer_lag` - Maximum allowed lag before readiness fails
- `timeout_ms` - Timeout for health check operations

### Chain Tip Tracking and Confirmation Modes

A single background task in the RPC layer owns the view of the chain tip. This task is the chain tip tracker (the tracker). It reads the
latest, safe and finalized block numbers from the endpoint. It derives the confirmed block, also called the confirmed tip, from the
configured rule. It publishes the result, together with the health of the Fast Confirmation Rule (FCR), on a watch channel. A watch channel
holds only the latest value. The indexer and the readiness checks read that channel and never derive a confirmed height of their own.

The tracker prefers a WebSocket `newHeads` subscription as its head source. Each new header starts one batched read of the safe and
finalized headers. At that moment, the fork choice of the consensus client for that head is up to date. The tracker polls the same batch at
a short fixed interval in three cases: the endpoint cannot serve the subscription, the subscription is disabled, or the socket goes silent.
While it polls, the tracker reconnects in the background.

At startup, a probe compares the chain identifier and the block hash of the first header with the HTTP endpoint. The probe detects
disagreement at the probed block. It does not prove that both URLs lead to the same node. If the probe finds mismatched observations, or if
the subscription is not supported, the tracker uses polling only. The tracker retries a connection failure with backoff.

The confirmed block follows one of four rules:

- `depth`: The latest block minus the configured depth. This is a fixed confirmation count with no formal guarantee.
- `safe_or_depth`: While FCR is healthy, the higher of the safe block and the latest block minus the depth. While FCR is degraded or
  unavailable, the latest block minus the depth. The lag behind latest never exceeds the depth. The indexer indexes blocks above the depth
  only when they are fast-confirmed.
- `safe`: The safe block only, with no depth fallback. If the safe block is slow (FCR stalled), the lag grows, up to about one epoch. If the
  endpoint never reports a safe block, the tracker publishes no tip. Then the indexer does not advance, and readiness reports not ready
  because the RPC check fails. If the safe tag disappears later, the confirmed block stays at its last value and readiness reports not
  ready. Safe is weaker than finalized. The safe block is the fast-confirmed block.
- `finalized`: The finalized block only. A missing tag has the same effect as in `safe` mode. Finalized is the strongest rule and allows no
  reorganization.

The FCR health has three states. FCR is healthy while the gap between latest and safe stays below the configured limit. It is degraded when
the gap is at or above that limit. It is unavailable when the endpoint exposes no safe block.

The tracker rejects an observation where safe is above latest or finalized is above safe. In that case, it keeps the previous tip. The
confirmed block never moves backwards. When the safe block regresses, the tracker keeps the previous value and counts the event.
Post-finality verification then decides if the regression affected blocks that the indexer already indexed.

The tracker also detects reorganizations from block headers. A separate background task receives the latest header (number, hash and parent
hash) from each tip refresh over a watch channel. It keeps the last 64 headers. If the parent hash of a new head differs from the stored
hash of the block below, the task fetches the headers below the head over HTTP in batches. It walks back to the common ancestor and logs the
ancestor and the old and new hashes at warn level. It counts the reorganization and records its depth, the number of stored blocks that the
new chain replaced. A block number gap without a hash mismatch is no reorganization. The task fetches the skipped headers, at most one
window per step. A reorganization deeper than the window is counted and logged with unknown depth. A header fetch has a time limit of 30
seconds. A failed or timed-out check is retried with the next new head, not on a timer. The counter counts observed switches between chains,
so an endpoint that alternates between two forks raises it repeatedly. Because the task runs apart from the refresh, a failed or hung header
fetch does not fail or hold up a tip update, and the published tip does not change. The header fetches share the RPC rate limiter with the
tip reads, so a burst of fetches can slow a later tip read. This detection is observability only. It removes no logs and re-indexes nothing,
and the indexer still recovers through post-finality verification.

The indexer waits for the next published confirmed tip instead of sleeping for a fixed block time. Then it fetches logs up to that block.
Readiness and the GraphQL server read the same cached confirmed block. Thus they measure lag against confirmed blocks without an additional
RPC call. The `chainInfo` GraphQL field reports the configured mode and the live FCR status. Clients can see from it which rule is in
effect.

Post-finality verification is a background task of the indexer. It reads indexed ranges again after the tracker reports them as final. It
compares the canonical logs with the stored logs on block number, block hash, transaction hash and log index. A failed read causes a retry
on the next tip update.

The start point of verification depends on the index. If an index exists at startup, the in-memory cursor starts a short lookback behind the
committed watermark. Thus one range fetch checks again the blocks that the daemon indexed shortly before a clean restart and that finalized
while the daemon was down. On an empty index, the cursor starts at the first finalized block.

A range that differs gets a second comparison on the next tip update. The reason is that a load-balanced or lagging backend can return an
empty or partial result without an error. If both comparisons find the same difference, the indexer persists the failure marker in the index
database and stops advancing. Readiness reads both the in-memory flag and the persisted marker in the database. Thus single-process daemons
and standalone API replicas both report the failure across restarts, until an operator restores or rebuilds the index.

The set of Safe contract addresses grows during indexing. For this reason, canonical Safe logs are exempt from the missing-from-store check.
Verification checks all stored logs, Safe logs included, strictly against the canonical chain. It checks logs of static contracts in both
directions.

### Finality Handling in Readiness Checks

The readiness check automatically accounts for blockchain finality to prevent false-positive "ready" states:

Readiness uses the confirmed block from the chain tip tracker, not the latest block that the RPC endpoint reports. The confirmation rule
determines how far the confirmed block trails the chain head.

Readiness compares the confirmed block with the indexer watermark. If the lag in confirmed blocks is within the maximum indexer lag, the lag
check passes. Readiness as a whole also needs a passing database check, a passing RPC check and no verification failure.

Readiness uses the confirmed block, not the chain head. Thus the indexer can pass the lag check while it is behind the tip by up to the
maximum indexer lag plus the confirmation distance of the active rule.

The example below uses Gnosis Chain in depth mode, with a maximum indexer lag of 10 blocks and a confirmation depth of 1 block:

- Latest RPC block: 1000
- Confirmed block: 999
- Indexed block: 989
- Calculated lag: 10 blocks
- Result: the lag check passes

The indexer is 11 blocks behind the RPC chain head (1000 - 989). But it is only 10 blocks behind the confirmed block, which is within the
acceptable threshold.

If the operator selects no other rule, all networks use depth mode. The network supplies the default depth. The indexer and readiness checks
use the same confirmed tip.

## Local Contract Deployment Variants

The local Anvil image can optionally deploy the Curvy contract suite (controlled by `BLOKLI_DEPLOY_CURVY`). When Curvy is enabled,
deployment and indexing are inseparable: deploying the suite without indexing its events would surface much later as a consumer-side
notes-root mismatch. The production binary remains HOPR-only.

The deployment artifact and generated Blokli configuration include the Curvy Aggregator, Vault, and PortalFactory addresses. The local HOPR
token is registered in the Curvy Vault after the development assets. The configured Aggregator extends the indexer's address/topic filter
only when Curvy indexing is explicitly enabled. Pending-note, committed-note, and committed-nullifier events are stored as append-only,
position-keyed records; zero padding is omitted and array-valued events are normalized into one row per array item. PortalFactory is
optional for direct-shield-only deployments and has no indexed event in the supported surface. When absent, only the Portal-specific GraphQL
queries are unavailable.

Committed notes and nullifiers receive independent dense, zero-based indices. The note index is the canonical leaf position in Curvy's
depth-30 Poseidon tree. The indexer advances a constant-space frontier transactionally with each committed-note event and persists completed
depth-14 shard roots when a 16,384-leaf boundary is crossed. This keeps steady-state indexer memory bounded; Blokli neither retains the full
tree nor generates user witnesses.

The tree's cryptographic behavior is defined by Curvy's canonical Rust core rather than reimplemented in Blokli. Poseidon hashing, field
encoding, tree geometry, and the versioned frontier snapshot format all come from that dependency. The tree version recorded on every
checkpoint detects an incompatible geometry or snapshot change across an upgrade.

Each state-changing Curvy log atomically persists its event rows, completed shard roots, and a checkpoint identified by the containing block
hash. Multiple state-changing logs in one block replace that block's checkpoint inside their respective transactions, so the latest
checkpoint describes all durable Curvy rows through the latest committed log. Pending-only blocks do not write redundant frontier snapshots.
A checkpoint records the tree geometry, dense note/nullifier counts, completed-shard count, tree root, and canonical frontier snapshot; it
is the sole persisted live frontier state.

GraphQL synchronization pages are pinned to one checkpoint and bounded by its counts, so concurrent indexing cannot change a client's
dataset. Note pages batch-associate the latest preceding pending-note announcement when available. Shard-root and tail-leaf pages let a
client bootstrap the compact tree representation without rebuilding every completed shard. Ownership detection and witness construction
remain local to the client and do not reveal which note it owns to Blokli.

On a reorganization, the Curvy handler removes event rows, shard roots, and checkpoints at or after the first affected block through the
indexer's derived-state rollback seam. The frontier is restored from the latest earlier checkpoint before canonical replacement logs are
replayed. Checkpoint counts are cross-checked against retained dense note and nullifier indices; missing or inconsistent state is fatal
because continuing would silently diverge dense indices and roots. Ordinary restarts restore the latest checkpoint, while the logs snapshot
remains the source for rebuilding all derived index state on a fresh installation.

GraphQL exposes position-paginated event history, checkpoint-pinned dense synchronization pages, and historical-to-live subscriptions. Curvy
view functions and non-note protocol state are read directly from the configured contracts through the RPC layer. State-changing calls use
Blokli's existing pre-signed raw-transaction boundary, keeping signing and proof construction outside the service. A failure in either
requested deployment prevents final address and configuration artifacts from being published.

## Design Principles and Patterns

### Event Sourcing

The database implements event sourcing pattern where state changes are stored as immutable events with position tracking. Benefits include
complete audit trail, point-in-time queries, and ability to reconstruct state from events.

### Watermark Pattern

The system maintains a watermark (block, tx_index, log_index) representing the last fully processed position. This enables exact resume
after restart, provides synchronization point for subscriptions, and prevents duplicate processing.

### Two-Phase Subscription

Subscriptions use two-phase model: Phase 1 delivers historical snapshot at watermark, Phase 2 streams real-time updates. Watermark
synchronization ensures no gaps or duplicates between phases.

### Separation of Concerns

Clear boundaries between components:

- Indexer responsible only for reading blockchain and storing events
- Database layer handles persistence and query optimization
- API layer handles client interaction and GraphQL schema
- Transaction system handles submission and monitoring

### Fail-Safe Design

System designed to fail safely:

- Indexer checkpoints watermark before processing each block
- Database transactions ensure atomic state updates
- Validation layers prevent invalid transactions from reaching blockchain
- Subscription setup synchronized to prevent missed events

## Conclusion

Blokli architecture is designed with these priorities:

**Reliability**:

- Event sourcing preserves complete history
- Reorg handling maintains consistency with blockchain
- Transaction safety through database ACID properties
- Watermark-based resume capability

**Performance**:

- Fast sync reduces initial synchronization time
- Dual databases reduce contention
- Efficient query patterns minimize database load
- Selective compression optimizes bandwidth

**Flexibility**:

- Standalone or embedded API deployment modes
- PostgreSQL or SQLite database backends
- Three transaction submission modes for different needs
- Configurable parameters for different environments

**Real-time Capability**:

- SSE subscriptions for live updates
- Event bus fan-out for efficient distribution
- Watermark synchronization prevents race conditions
- Background transaction monitoring

**Maintainability**:

- Clear component boundaries
- Trait-based abstractions
- Comprehensive error handling
- Type-safe database access

This architecture supports development environments (single process, SQLite) through production deployments (separated components,
PostgreSQL) while maintaining consistent behavior and programming model across all configurations.
