# blokli-network in practice

Status: draft. Companion to [p2p-network.md](p2p-network.md), which defines the protocol. This document describes how a HOPR node and
bloklids work together when a node uses blokli-network next to the GraphQL API: where each answer comes from, what the node sees over time,
what goes wrong and how it shows, and how to watch both paths side by side.

## 1. The setup

A minimal network has three bloklids and one node. Two bloklids publish; the third only serves the API, possibly in a faster confirmation
mode. The node pins the two publishers, since a new publisher does not count until it has earned a score (section 4).

```mermaid
flowchart TB
    chain[("Chain")]
    subgraph pubs["Publishers (confirmation mode: finalized)"]
        b1["bloklid A: index, API, publish"]
        b2["bloklid B: index, API, publish"]
    end
    b3["bloklid C: index, API only"]
    subgraph node["HOPR node"]
        conn["Connector"]
        p2p["p2p client: replica"]
        http["API client"]
    end
    cmp["Comparison tool (section 6)"]
    chain --> b1
    chain --> b2
    chain --> b3
    b1 <-.->|"gossip, sync, DHT"| b2
    b1 -.->|"updates, snapshots"| p2p
    b2 -.->|"updates, snapshots"| p2p
    p2p --> conn
    http --> conn
    http -->|"transactions, balances, nonce"| b3
    b1 -.->|"updates, snapshots"| cmp
    b2 -.->|"updates, snapshots"| cmp
    cmp -->|"same entities over GraphQL"| b3
```

Every publisher indexes the chain itself. The API bloklid can be one of the publishers; it does not have to be.

### 1.1 Layers

Each bloklid and each node runs the same network stack. Three services share one iroh endpoint: the gossip topic for live data, the sync
protocol for catching up, and the DHT for finding publishers. A node runs the same three, but in the DHT only as a client.

```mermaid
flowchart TB
    subgraph app["Application"]
        direction LR
        pubapp["bloklid: indexer, publisher (derive, sign)"]
        conapp["node: p2p client (replica, reputation, quorum)"]
    end
    proto["Protocol: canonical encoding, digests, signed attestations, records"]
    subgraph svc["blokli-network services"]
        direction LR
        gossip["Gossip topic, one per HOPR network and version: block updates, snapshot attestations"]
        sync["Sync, request and response: snapshot attestations, snapshots, updates after a block"]
        dht["DHT, request and response: publisher records"]
    end
    iroh["iroh endpoint: QUIC, addressed by endpoint id, hole punching"]
    infra["Relays (n0 by default, or own); addresses come from the DHT"]
    app --> proto --> svc --> iroh --> infra
```

What each layer carries:

- The gossip topic is a broadcast tree that every member forwards on. Publishers send their signed block updates and snapshot attestations
  into it; nodes join the same topic to receive them, and forward them like any member. An update too large for a gossip message travels as
  its attestation only, and the node fetches the body over sync.
- Sync is point to point: a node asks one publisher for its snapshot attestations, a snapshot, or the updates after a block.
- The DHT maps "publishers of this chain" to signed PublisherRecords (publisher key, endpoint id, addresses). Only publishers store records;
  nodes only look up.
- iroh turns an endpoint id into a connection, directly or through a relay when both sides are behind NAT.

Trust does not depend on any of these paths: a node accepts state only for the publisher signatures it carries, whoever delivered it.

### 1.2 Many bloklids and many nodes

The same network seen through each service. Four bloklids publish and five nodes consume.

The DHT: publishers only. Each publisher stores its record with the publishers closest to the publisher-list key and refreshes it every 10
minutes. Nodes ask the DHT and store nothing.

```mermaid
flowchart LR
    subgraph members["DHT members (publishers)"]
        A["bloklid A"] --- B["bloklid B"]
        B --- C["bloklid C"]
        C --- D["bloklid D"]
        D --- A
        A --- C
    end
    n1["node 1"] -. "FIND publishers" .-> A
    n2["node 2"] -. "FIND publishers" .-> C
    n3["node 3"] -. "FIND publishers" .-> D
```

The gossip topic: publishers and nodes together. Each member keeps a few active neighbours and forwards what it receives, so an update from
one publisher reaches every member without the publisher sending it to each one. Nodes forward but never sign.

```mermaid
flowchart LR
    A["bloklid A"] === B["bloklid B"]
    B === C["bloklid C"]
    C === D["bloklid D"]
    A === n1["node 1"]
    B === n2["node 2"]
    n1 === n3["node 3"]
    C === n4["node 4"]
    D === n5["node 5"]
    n4 === n5
    n2 === n3
```

Sync and the API: point to point. A node fetches from any publisher that counts for it, usually several, and sends its transactions to the
one bloklid API it is configured with.

```mermaid
flowchart LR
    A["bloklid A"]
    B["bloklid B"]
    C["bloklid C"]
    D["bloklid D"]
    n1["node 1"]
    n2["node 2"]
    n3["node 3"]
    n1 -- "snapshot" --> A
    n1 -- "updates after N" --> B
    n2 -- "snapshot" --> B
    n3 -- "snapshot" --> C
    n2 -- "updates after N" --> D
    n1 -. "transactions, balances" .-> api["bloklid A API"]
    n2 -. "transactions, balances" .-> api2["bloklid C API"]
    n3 -. "transactions, balances" .-> api
```

How the load spreads: gossip costs a publisher a few neighbours whatever the number of nodes; the DHT costs it lookups; sync costs it one
transfer per node that starts or falls behind, limited to four snapshot transfers at a time. Nodes that start together spread over the
publishers that signed the snapshot.

### 1.3 A node starting

```mermaid
sequenceDiagram
    participant N as Node
    participant DHT as DHT members
    participant G as Gossip topic
    participant P1 as Publisher A
    participant P2 as Publisher B
    N->>DHT: look up publishers of this chain
    DHT-->>N: signed PublisherRecords (A, B, ...)
    N->>G: join the topic through some of them
    N->>P1: GetSnapshotAttestations
    N->>P2: GetSnapshotAttestations
    Note over N: pick the newest snapshot whose digest has quorum
    N->>P1: GetSnapshot(M), from a publisher that signed it
    P1-->>N: snapshot M, checked against the digest
    N->>P2: GetUpdates(after M)
    P2-->>N: updates since M, each applied once it has quorum
    N->>P1: GetSafeState(own Safe, B)
    N->>P2: GetSafeState(own Safe, B)
    P1-->>N: SafeRead, signed
    P2-->>N: SafeRead, signed
    Note over N: Safe state accepted once k publishers signed the same values
    G-->>N: new block updates, live from now on
```

### 1.4 A bloklid joining as a publisher

```mermaid
sequenceDiagram
    participant B as New bloklid
    participant Boot as Bootstrap peers
    participant DHT as DHT members
    participant G as Gossip topic
    participant N as Nodes
    B->>B: index the chain until synced (finalized mode)
    B->>Boot: connect, learn the routing table
    B->>DHT: PUT its PublisherRecord under the publisher-list key
    B->>G: join the topic through up to 8 publishers found in the DHT
    loop every finalized block with published logs
        B->>G: signed block update
        G-->>N: delivered with the other publishers' updates
        N->>N: B's digest matches the quorum, its score rises
    end
    Note over N: after 100 agreeing blocks B counts toward k
    loop every 10 minutes
        B->>DHT: refresh the record
    end
```

## 2. Where each answer comes from

The connector calls the same client traits whichever client answers them. With the p2p client, the answers split as follows.

| What the connector asks                                       | With the API only | With blokli-network                                             |
| ------------------------------------------------------------- | ----------------- | --------------------------------------------------------------- |
| Accounts, keys, announcements, multiaddress                   | API               | Replica                                                         |
| Channels (balance, status, ticket index, epoch, closure time) | API               | Replica                                                         |
| Ticket price, winning probability, key binding fee            | API               | Replica                                                         |
| Redeemed ticket statistics                                    | API               | Replica                                                         |
| Services, service types, service registry configuration       | API               | Replica                                                         |
| Domain separators                                             | API               | Replica                                                         |
| Node–Safe registration                                        | API               | Replica                                                         |
| Safe module, owners, threshold                                | API               | Signed reads from k publishers                                  |
| Safe wxHOPR allowance                                         | API (RPC read)    | Signed reads from k publishers                                  |
| Contract addresses and chain id                               | API               | Node configuration: they define the network id the node follows |
| Chain info (network name, finality, closure grace period)     | API               | API: from configuration and an RPC read at start                |
| Native and token balances, transaction count                  | API (RPC read)    | API: live chain reads, not indexed state                        |
| Sending a transaction, its status                             | API               | API                                                             |
| Module address prediction                                     | Computed locally  | Computed locally                                                |
| Subscriptions to account and channel changes                  | API (SSE)         | Replica: each applied update                                    |

So a node with the p2p client still needs one bloklid API, but it trusts that API only for balances, the nonce, chain info, and its own
transactions. Everything derived from logs comes from the quorum, and its Safe state from signed reads by k publishers.

## 3. Freshness: two clocks

The replica and the API do not show the chain at the same moment.

- The replica holds state as of the last finalized block that reached quorum. Publishers sign only finalized blocks (p2p-network.md 5.2), so
  the replica lags the chain head by the finality delay of the chain, a few minutes on Gnosis Chain, plus gossip and the quorum wait.
- Balances and the transaction count come from the API, which reads them from the chain at the latest block.
- The API's indexed state lags by whatever confirmation mode its bloklid runs. A publishing bloklid runs in `finalized` mode, so its API
  lags as much as the replica; a bloklid in a faster mode is ahead of it.

The node therefore mixes two clocks. Funding a channel shows it best:

```mermaid
sequenceDiagram
    participant N as Node
    participant A as API bloklid
    participant C as Chain
    participant P as Publishers
    participant R as Replica (on the node)
    N->>A: send fund-channel transaction
    A->>C: broadcast
    C-->>A: included in block N
    A-->>N: transaction confirmed
    N->>A: token balance?
    A-->>N: lower by the amount (read at the latest block)
    N->>R: channel balance?
    R-->>N: unchanged: block N is not finalized yet
    Note over N,R: the funds look missing until block N is final
    C-->>P: block N finalized
    P->>R: signed update N, quorum reached
    N->>R: channel balance?
    R-->>N: raised by the amount
```

The connector must treat a confirmed transaction and the indexed state it changes as separate events, and wait for the replica to reach the
transaction's block before it relies on the state it changed. The p2p client knows the block of its replica, so it can expose that wait.
Today the same gap exists with an API bloklid in `finalized` mode; the p2p client makes it the normal case.

## 4. What a node goes through

```mermaid
stateDiagram-v2
    [*] --> Pinned: start with at least k pinned publishers
    Pinned --> WaitSnapshot: publishers found, snapshot attestations asked
    WaitSnapshot --> Installed: newest snapshot with quorum fetched and checked
    Installed --> Following: updates after the snapshot fetched
    Following --> Following: each quorum update applied
    Following --> Stalled: a gap nobody fills
    Stalled --> Installed: next snapshot with quorum
    Following --> Halted: two quorums disagree
    Halted --> APIFallback: if configured
```

What each phase means in practice:

- Pinned. A new publisher starts below the threshold and counts after agreeing with 100 accepted blocks, which on a quiet network takes as
  long as 100 blocks with HOPR activity. A node therefore cannot start from publishers it finds in the DHT alone: it pins HOPR-run ones and
  lets the others earn a place.
- Waiting for a snapshot. Publishers take snapshots at every multiple of the snapshot interval (720 blocks, an hour on Gnosis Chain, by
  default), and only once synced. On a network whose publishers have just started, a node waits up to one interval before it can start.
  Afterwards it starts from the newest snapshot and fetches the updates since then, so later starts take seconds.
- Following. Updates arrive by gossip. A missing one is fetched with GetUpdates from a publisher that counts.
- Stalled. Each update names the previous published block, so the replica cannot skip a block. If every publisher skips the same block (for
  example a log none could apply), no update fills the gap and the replica waits for the next snapshot: up to one snapshot interval without
  new state. Section 5 lists the causes seen so far.
- Halted. Two different digests with quorum for one block mean at least k counting publishers lied or have a bug. The replica stops and
  reports unhealthy; with fallback configured the node returns to the API.

## 5. What goes wrong, and how it shows

The ways honest publishers can fail to agree, or fail to publish, and what a node sees:

- Ties and ordering. Anything that one index orders by insertion time and another by log position makes honest publishers disagree, which is
  why announcements of one node in the same block are ordered by log position. A split between honest publishers shows as a block that no
  digest takes to quorum: the replica stalls rather than applying wrong state.
- State not determined by logs. Safe owners, the Safe allowance and chain info come partly from RPC reads, at times that differ between
  publishers. Publishing them as they are stored would make honest publishers disagree, so Safe state and the allowance are read from the
  chain at a block the node names, on request, and chain info is not published.
- Contracts anyone controls. Reading a contract at a fixed block is deterministic only while the contract behaves. A contract registered as
  a node Safe can run out of gas on one provider and not another, or answer with unbounded data. Reads of contracts that anyone can deploy
  need a fixed gas limit and size limits, and one bad contract must not fail a whole snapshot.

- Slow derivation. Deriving runs while the indexer waits, with 10 seconds per block and 60 seconds per snapshot. Past that the block is
  skipped. Anything slow in derivation, chain reads included, delays the API of that bloklid too.
- Equivocation. A publisher that signs two digests for one block is caught by any node that sees both, drops far below the threshold and is
  kept as evidence. Forgiving honest mistakes (a bug fixed, a re-index) is an open question.

## 6. Watching both paths side by side

A comparison tool makes the two paths visible next to each other without touching the node. It is a development binary, not part of the node
or of bloklid.

- It joins blokli-network as a consumer with pinned publishers and builds the replica, with the same rules as a node.
- For each applied update it takes the entities the update touched and asks the API bloklid for the same entities over GraphQL.
- It prints one line per block: block number, signers, entities compared, and any difference field by field.

The API answers with its current state, not the state as of a past block, and several tables keep only their current value. The tool
therefore compares only when the API's indexed block equals the replica's block, and keeps the update's entities until that holds or a later
update supersedes them. Pointing it at a publisher's own API keeps both on the same clock.

Expected differences, so that they do not read as bugs:

- what is not published (Safe state and the allowance, which come from signed reads, and chain info);
- preset Safes, which the API serves and updates carry only once a log touches them;
- blocks the API bloklid indexed while the publishers skipped them, seen as a replica that lags until the next snapshot.

Any other difference is a bug in one of the paths, or a lie that reached quorum, which is what the tool is for.

A second form of the same check is an integration test: a local chain, two publishing bloklids and a consumer. The test sends transactions
(announce, open and fund a channel, redeem, register a Safe) and checks that the replica and the API agree once both reach the same block.
It repeats in CI, where the tool only shows a live run.
