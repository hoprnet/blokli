# blokli-network: Decentralized Distribution of Indexed State

Status: draft. Scope: how bloklid instances publish indexed state over a peer-to-peer network and how HOPR nodes consume it. The protocol
itself is specified in its own RFC (draft RFC-0017, number provisional), which is independent of transport and implementation. This document
and [p2p-network-options.md](p2p-network-options.md) describe blokli's implementation and its choices. Other RFCs cited here, such as
RFC-0015, are references only.

## 1. Motivation

Without blokli-network, a HOPR node reads chain state from one bloklid through the GraphQL API. That bloklid is a single point of failure
and a single point of trust: if it is down, wrong, or malicious, the node has no way to notice or to switch.

blokli-network removes that dependency for reads. Every bloklid indexes the chain on its own and, in addition, publishes the derived state
it computed. Any operator can run a bloklid and publish. A node does not trust one bloklid: it accepts a piece of state only when enough
independent bloklids, counted by the reputation the node has given them, published the same thing.

blokli-network uses the transport HOPR plans to replace libp2p with. It is a separate network, used only by bloklids (publishers and DHT
members) and nodes (consumers); the HOPR node network may join it, not the other way around.

## 2. Goals and non-goals

Goals:

- Any bloklid can publish derived state; no allow-list.
- A node accepts a snapshot or a live update only when it reaches a quorum of k counting publishers (1 ≤ k ≤ N, set by the node).
- Nodes find publishers through a DHT, without depending on one HOPR-run endpoint for discovery.
- The GraphQL API keeps working unchanged.
- The connector in hopr-impls does not change: the p2p client implements the same client traits as the HTTP client.

Non-goals:

- Transaction submission over p2p. Writes stay on the GraphQL API of one bloklid, together with the balance and nonce lookups that the API
  answers through a live RPC request.
- Verifying state against the chain on the node. The node trusts the quorum, not an RPC.
- Anonymity of publishers or consumers. Chain state is public, so the blinded slots and anonymous sessions of RFC-0015 are not used.
- Tying publisher or DHT identities to on-chain HOPR identities.
- Curvy state. The connector does not use it.

## 3. Roles

- **Publisher**: a bloklid with p2p publishing enabled. It indexes the chain, computes a digest per finalized block that changed published
  state, signs it, and gossips the block's update. It also serves snapshots and past updates, and takes part in the DHT.
- **Consumer**: a HOPR node (hoprd, edge-client) running the p2p client. It discovers publishers, scores them, keeps a local replica of the
  state built from a quorum snapshot plus quorum live updates, and answers the connector's queries from that replica.
- **DHT member**: every publisher. Consumers query the DHT but do not store records in it.

Identity: each publisher has a long-lived Ed25519 publisher key, separate from the key of its iroh endpoint (section 6). Every attestation
is signed with the publisher key, and reputation is attached to it.

### 3.1 Diagrams

Where each piece of data comes from. Solid arrows are the GraphQL path; dashed arrows are blokli-network.

```mermaid
flowchart LR
    chain[("Gnosis Chain")]
    rpc["RPC provider"]
    subgraph B["bloklid (publisher)"]
        idx["Indexer"]
        db[("Database: logs, state, history")]
        api["GraphQL API"]
        pub["Publisher: derive, sign"]
        net["blokli-network: gossip, sync, DHT"]
    end
    subgraph N["HOPR node (hoprd, edge-client)"]
        conn["Connector"]
        p2pc["p2p client: replica, reputation, quorum"]
        httpc["API client"]
    end
    chain --> rpc
    rpc -->|"finalized logs"| idx
    idx --> db
    db --> api
    rpc -->|"Safe reads on request, at block B"| pub
    db -->|"state touched by block N"| pub
    pub --> net
    net -.->|"block updates, snapshots, publisher records"| p2pc
    p2pc -.->|"queries, subscriptions"| conn
    conn -->|"transactions, balances, nonce"| httpc
    httpc --> api
    api -->|"send transaction, live balance reads"| rpc
    httpc -.->|"fallback when the replica is unhealthy"| api
```

One finalized block, from the chain to a node.

```mermaid
sequenceDiagram
    participant C as Chain (via RPC)
    participant P1 as Publisher 1
    participant P2 as Publisher 2..n
    participant G as Gossip topic
    participant R as Node (p2p client)
    C->>P1: finalized block N, its logs
    C->>P2: finalized block N, its logs
    P1->>P1: index, derive update N, digest, sign
    P2->>P2: same, independently
    P1->>G: SignedBlockUpdate N (or attestation only if too large)
    P2->>G: SignedBlockUpdate N
    G->>R: updates and attestations
    R->>R: count signers that meet the threshold
    alt k publishers signed the same digest and N follows the replica
        R->>R: apply N, raise the signers' scores
    else gap in what gossip delivered
        R->>P1: GetUpdates(after last applied)
        P1->>R: updates, then quorum check as above
    else two digests reach quorum for N
        R->>R: halt the replica, mark unhealthy, keep the evidence
    end
```

The phases of a node.

```mermaid
stateDiagram-v2
    [*] --> Discover: start (needs k pinned publishers)
    Discover --> Snapshot: publishers found in the DHT
    Snapshot --> Live: snapshot digest with quorum fetched and checked
    Live --> Live: quorum update applied
    Live --> CatchUp: gap in gossip
    CatchUp --> Live: GetUpdates filled the gap
    CatchUp --> Snapshot: three rounds without progress
    Live --> Unhealthy: conflicting quorums
    Unhealthy --> [*]: halt, fall back to the API if configured
    note right of Live
        Transactions, balances and the nonce
        always go to one bloklid API.
    end note
```

### 3.2 HOPR networks

A HOPR network is one deployment of the HOPR contracts on one chain; several can share a chain. A bloklid indexes exactly one HOPR network,
and a node follows exactly one. Everything blokli-network separates or signs is bound to the network id: the Keccak-256 hash of a domain
separator, the chain id and the addresses of the network's contracts (token, xHOPR token, channels, announcements, node Safe registry, node
Safe migration, node stake factory, module implementation, ticket price oracle, winning probability oracle, service registry), with zero for
a contract the deployment does not have.

Both sides compute the network id from their configuration, never from the network. Publishers of two deployments on one chain therefore
never mix, a misconfigured bloklid forms a network of its own instead of disagreeing with everyone, and a deployment that changes a contract
is a new network.

## 4. Transport

The transport is iroh: QUIC connections addressed by endpoint id, with hole punching and relay fallback. Live updates use a gossip overlay
(iroh-gossip, one topic per network id and protocol version; the topic id is the Keccak-256 hash of `blokli-network/blocks/v1` and the
network id). Snapshots, past updates and DHT requests use request/response protocols on dedicated ALPNs.

Peers find each other's addresses through the DHT itself: every DHT member is known by its endpoint id, the IP addresses it is reachable on,
and its relay URL. A peer behind NAT is reached through its relay, then upgraded to a direct connection by hole punching. A relay URL
learned from another peer is used only if it is one of the relays the bloklid is configured with, so a peer cannot make others connect to
arbitrary hosts. By default an endpoint uses n0's public relays; operators can switch to their own relays or disable them, and then list
reachable addresses of their bootstrap peers. n0's DNS and pkarr address lookup is opt-in. A bloklid joins the DHT through configured
bootstrap peers, then joins the gossip topic through publishers it finds in the DHT (section 8).

Gossip forwards a message before the application has verified it, so a peer can make others relay messages that fail verification. They cost
bandwidth but are never accepted. Requests are rate limited per peer (sections 6 and 8), and consumers score publishers (section 7).

One protocol version identifies the encoding, the digest rules and the set of state kinds. It is part of every ALPN, topic and attestation,
so publishers running different versions never count toward the same quorum. Any change to any of them, including a new state kind, requires
a new protocol version.

## 5. What is published

### 5.1 Derived state

Publishers publish derived state, not raw logs: the entities the connector reads, in their latest version per block. A state kind is
published only if every publisher derives it the same way from finalized chain data, so that honest publishers sign the same digest.

Published:

- accounts (keys, key id, latest announced multiaddress, Safe registration) and node–Safe registrations;
- channels (balance, status, ticket index, epoch, closure time);
- ticket parameters (price, winning probability) and the key binding fee;
- the domain separators of the channels, ledger and node Safe registry contracts, once any is announced;
- service types, service entries (a deregistered entry is removed, like a Safe registration) and the service registry configuration, once a
  log changed it;
- redeemed ticket statistics per node and Safe. A ticket redemption publishes the destination's statistics under every Safe, since the Safe
  it was recorded under can change within the block.

Read on request instead of published: a Safe's module, owners and threshold, and its wxHOPR allowance towards the Channels contract (5.5). A
node reads them for its own Safe, at start and rarely after, so publishing them for every Safe at every block would be work nobody uses.

Not published, because the index does not derive it from finalized chain data alone:

- Chain info: the chain id, contract addresses, network name and finality come from configuration and are the same for every publisher of a
  network (the chain id and contract addresses are part of the network id, which every attestation carries); the channel closure grace
  period is read by RPC at start.

Each new state kind takes a new tag at the end of the canonical order, so the encoding and digest of the existing kinds do not change.

### 5.2 Only finalized blocks

The indexer can revisit blocks after a reorganization, and bloklid operators can choose different confirmation modes. A digest is only
comparable across publishers if they all describe the same block. Publishers therefore attest only blocks at or below the chain's finalized
block. A node's view lags the chain head by the finality delay; on Gnosis Chain this is the price of agreement without chain verification.

Several tables of the index keep only their current value (chain info, node–Safe registrations; revoking an announcement deletes it), so the
state as of an earlier block cannot be read back. The publisher therefore reads a block's state right after the indexer commits that block
and before it processes the next one, and publishing requires the `finalized` confirmation mode: in that mode every committed block is
final. Only blocks committed after the indexer has caught up are published; blocks indexed while syncing reach consumers through snapshots.

A block is published when it holds at least one log of a published kind. Each such log names the entities it touches (for example a channel
event touches its channel; a node–Safe registration touches the node's account and its registration). The update carries the state of those
entities after the block. Its previous block is the last earlier block with a log of a published kind, read from the stored logs, so it does
not depend on what a publisher saw or published before. A block is skipped, never signed partially, when one of its logs was not applied by
the indexer or when reading its state fails. A skipped block still counts as the previous block of the next update, so a consumer can see a
gap that no publisher fills, for example when every publisher fails on the same block. It recovers from the next snapshot.

Announcements of one node in the same block are ordered by their log position, so every publisher takes the same one as the latest.

### 5.3 Canonical encoding and block digest

For each finalized block that changed state, a publisher builds the block update: the latest version of every entity the block changed, one
entry per entity, in canonical order (state kind, then entity key). Each entry has exactly one binary encoding: fixed-width big-endian
integers, length-prefixed variable fields, a one-byte tag for optional fields, and no maps. Decoders reject anything else (unsorted or
duplicate entries, unknown tags, trailing bytes), so decoding and re-encoding gives back the same bytes.

The encoded block update starts with the protocol version and binds the network id, block number, block hash and the previous block that
changed state. Blocks with no state change are not published; the previous block lets a consumer detect a gap. The block digest is
Keccak-256 over a fixed domain separator and the encoded block update.

Values are encoded in their on-chain form wherever one exists: balances as 32-byte integers, the winning probability as its 7-byte on-chain
encoding (never as a floating-point number), channel closure time as whole seconds since the UNIX epoch, and multiaddresses in their binary
form. Packet keys must be valid curve points.

An account is published with its latest announced multiaddress only, as the GraphQL API serves it. Anyone can announce an arbitrary
multiaddress on-chain, so a size limit cannot be enforced by failing the block: one oversized announcement would stop every publisher at
once. Instead the limit is part of the derivation that every publisher applies the same way: an account whose latest multiaddress is longer
than 512 bytes is published as not announced. Decoders reject more than one multiaddress per account and anything over the size limit.

A publisher only accepts entries that decode back to themselves, so it never signs bytes that its peers would reject. Consumers decode
messages from untrusted peers; the transport caps the message size before decoding.

Two honest publishers on the same chain and the same protocol version MUST produce byte-identical block updates. Anything that breaks this
(floating point, locale or time-zone dependent formatting, database row order or identifiers, indexer version differences that change
derived values) is a protocol bug. It shows up as a stalled quorum. The protocol crate pins the wire format with a snapshot test, and a
publisher test checks that two independent indexes of the same chain produce identical digests.

Account key identifiers are published. They come from the on-chain key binding of each account, not from the database, so every publisher
derives the same identifier for the same address.

### 5.4 State digest and snapshots

A snapshot is the full derived state at a finalized block. Its digest is a hash over the sorted, encoded entities. A publisher takes a
snapshot at every synced block that is a multiple of the snapshot interval (720 blocks by default), so a publisher that just started attests
the same snapshots as one running for months.

The indexer only processes blocks that hold logs, or start a poll batch, and batches differ between publishers. When a multiple was skipped,
the publisher takes its snapshot before it writes anything of the next processed block: the index then holds the state of every block in
between, which changed nothing. At most the two newest skipped multiples are taken. A multiple the indexer processes is taken right after
that block's update.

A snapshot holds only existing state: a node whose Safe registration was removed is absent, while its block update carries the registration
without a Safe. A snapshot also names the last block whose update it includes, so the next update applies on top of it. The snapshot derived
from the index equals the replay of every block update, which a test checks. The derivation reads every published table while indexing
waits, for at most 60 seconds; a slower database skips that snapshot.

### 5.5 Safe reads on request

The index does not hold a Safe's state at a given block: it learns a Safe from a log that names it, its owners may have changed before that
in logs it was not watching, and the API reads owners and the allowance over RPC at the latest block. The connector needs this state only
for the node's own Safe, at start, and never for path selection or channel opening. So a node asks for it, and publishers read it from the
chain when asked:

1. The node picks a block B: the last block its replica applied, which is finalized.
2. It sends `GetSafeState(safe, B)` to several counting publishers.
3. Each publisher reads the Safe from the chain at B: owners and threshold, the HOPR node management module (the first of the first 16
   enabled modules that reports being one), and the wxHOPR allowance of the Safe towards the Channels contract. It answers with a SafeRead
   signed by its publisher key. A publisher that has not indexed up to B answers NotYet.
4. The node accepts the values once k counting publishers signed the same ones for B.

Every honest publisher reads the same finalized block, so it reads the same values, and a read is as fresh as the node's replica. Changes
made without a log are no problem, since nothing is derived from logs.

How a publisher reads:

- A read is two Multicall3 `aggregate3` calls at B, each allowing its inner calls to fail: the first asks for the owners, the threshold, the
  first page of 16 modules and the allowance; the second asks each listed module whether it is the HOPR node management module. Both calls
  come from the zero address, at gas price 0 and with a fixed gas limit, so that their outcome does not depend on the RPC client's defaults.
- An inner call that fails, or returns data that does not decode, is the chain's answer for that block: the field is answered as unknown (no
  module, or owners unknown). Owners are answered sorted, with the threshold, and as unknown beyond 16 owners.
- Any failure of the outer call (transport, rate limit, pruned state, no Multicall3 at B) makes the publisher answer Busy: it never signs a
  value it did not read.
- Anyone can register a contract as a node Safe, so these reads run code an attacker controls. The fixed gas limit is shared by the inner
  calls of one Safe only, so a contract that misbehaves only fails reads of itself.

What a publisher answers, and at what cost:

- It answers only for a Safe its index knows (a Safe contract or a node–Safe registration) and only for B at most 720 blocks below its last
  indexed block; otherwise NotFound, unsigned.
- Reads use their own RPC client, with its own request budget (`[p2p] safe_read_max_requests_per_sec`), so they never spend the indexer's
  budget.
- Each peer gets one read in flight and 6 reads per 10 seconds; at most 8 reads run at once, each within 8 seconds. Beyond that the
  publisher answers Busy. Answers are cached per (Safe, block).

Reads never touch the indexing path: Safe logs do not make a block published, and indexing never waits for a read.

## 6. Messages

All messages carry the protocol version and are signed by the publisher key, an Ed25519 key. It is not the key of the iroh endpoint: the
endpoint key also signs TLS handshakes, relay challenges and address records, and keeping the two apart rules out any reuse of a signature
across protocols. Consumers trust a message because of the publisher signature it carries, never because of the peer that delivered it; the
PublisherRecord (below) links a publisher key to its endpoint. Each kind of signed message has its own length-prefixed domain separator, so
a signature over one kind can never be replayed as another.

- **BlockAttestation**: network id, block number, block hash, previous published block number, block digest, publisher key, signature. The
  signature covers every other field. Two valid attestations by the same publisher for the same block number that differ in block hash,
  previous block or digest prove that the publisher signed two states for one block.
- **SignedBlockUpdate**: the attestation followed by the encoded block update. A consumer checks the signature and that the attestation's
  header and digest match the update it carries.
- **GossipMessage**: what is sent on the gossip topic, a one-byte tag then a SignedBlockUpdate, only its BlockAttestation when the update
  does not fit the gossip message size limit (64 KiB by default), or a SnapshotAttestation. An attestation sent alone still counts toward a
  quorum; the update itself is fetched with GetUpdates.
- **SnapshotAttestation**: network id, snapshot block number, last included update, entry count, state digest, publisher key, signature.
  Gossiped when the snapshot is taken and served by the publisher; not stored in the DHT (see 8.2).
- **SafeRead**: network id, block, Safe address, module, owners and threshold, allowance, publisher key, signature. The answer to
  GetSafeState (5.5).
- **PublisherRecord**: publisher key, iroh addressing information, supported protocol versions, network id, sequence, timestamp, TTL, signed
  by the publisher key and by the endpoint key. Stored in the DHT.

Requests and responses, on their own ALPN, one request per stream:

- **GetSnapshotAttestations**: the attestations of the snapshots a publisher serves, newest first.
- **GetSnapshot(block)**: the whole snapshot in one response (at most 512 MiB); the consumer checks it against an attestation with quorum.
- **GetUpdates(after_block)**: up to 256 signed block updates after a block, in order, for catching up after a snapshot or a disconnect.
  Updates name their previous block, so the consumer asks again from the last one.
- **GetSafeState(safe, block)**: a SafeRead of the Safe at that block, NotYet when the publisher has not indexed up to it, NotFound for an
  unknown Safe or a block outside the window, or Busy (5.5).
- **DHT PING, FIND_NODE, GET_RECORDS and PUT_RECORD**, as in 8.

A publisher keeps its last two snapshots and every update since the older one (at most 100,000 updates or 256 MiB), serves NotFound for
anything older or after a gap in what it published, and Busy when four snapshot transfers, or one to the same peer, are already running. A
snapshot is written in 1 MiB parts, each within 10 seconds, so a slow reader loses its transfer. A client checks the entry count its
attestation states before decoding the entries, then the snapshot against the attestation. Requests are rate limited per peer as in the DHT.
Snapshots are sent whole rather than in chunks, since Gnosis Chain state is far below the limit.

## 7. Consumer rules

How state reaches a consumer (gossip, sync, the DHT) is separate from why the consumer accepts it. The rules below accept state on a quorum
of publisher signatures, with reputation deciding which publishers count. Proofs of the state against a state root committed on a verifiable
chain, for example if HOPR's contracts move to a rollup, could replace or complement the quorum without changing the encoding, the digests
or the messages. The transport, the DHT and the network id stay as they are in either case.

### 7.1 Quorum

A consumer sets k (minimum 1) and the reputation threshold at or above which a publisher counts. Every counting publisher weighs one. For
each block or snapshot it collects attestations per digest and accepts a digest once k distinct counting publishers signed it.

- Snapshot: the data may come from any single publisher; it is accepted only if its digest matches a digest with quorum. A consumer asks
  publishers for their snapshot attestations, fetches the newest snapshot whose digest reached quorum from one of the publishers that signed
  it, and never installs a snapshot older than its replica.
- Live updates: applied strictly in block order. An update with quorum applies only once it follows the replica. When gossip leaves a gap,
  the consumer fetches the updates after its replica from publishers that count, asking at most 16 of them; after three rounds without
  progress it starts again from a newer snapshot. Fetching runs apart from gossip.
- Conflict: if two digests for the same block both reach quorum, or a quorum update's history disagrees with the replica, the consumer stops
  applying updates, reports unhealthy, and falls back to the API if configured. This cannot happen while fewer than k counting publishers
  are dishonest.
- Counting: attestations are counted per (publisher key, digest), never per message. A publisher can produce several valid signatures over
  the same content; they count once.
- Evidence: only attestations whose signatures were checked count, and only as evidence against their publisher. An attestation that does
  not match the update it arrived with says nothing about its publisher, since any relaying peer can attach another update to it.
  Equivocations are kept as evidence, at most 256.
- Safe reads: a SafeRead is accepted once k counting publishers signed the same values for the same Safe and block (5.5). A publisher that
  signs two different SafeReads for one Safe and block is ignored for that read and logged, but its reputation does not change: honest
  publishers behind RPC providers that run different clients could disagree on a contract that behaves differently per client.

### 7.2 Reputation

Reputation is computed by each consumer from what it observes, saved locally and restored at start. It is never exchanged between peers, so
it cannot be inflated by gossip.

- A new publisher starts 100 below the threshold, so it counts after agreeing with 100 accepted blocks.
- Agreeing with an accepted digest adds one, up to a maximum of 1,000. Silence on an accepted block costs one, but only once 32 more blocks
  were accepted: until then a late attestation that agrees is credited, since gossip does not deliver every publisher at once.
- Signing a digest that conflicts with an accepted quorum sets the score to 10,000 below the threshold. Two signed conflicting attestations
  for the same block are proof of misbehavior. They do not prove malice: a bloklid bug fixed within one protocol version, a re-index that
  computes the previous block differently, or a publisher signing before the chain's finalized block can produce them too.
- Operators pin publishers they trust (for example, HOPR-run bloklids) with a fixed score. With the default scores nobody counts at first,
  so a consumer must pin at least k publishers and refuses to start otherwise. An initial score at the threshold would make every new
  publisher count at once, letting k fresh keys sign a forged snapshot; that setting exists for tests only.
- At most 4,096 publishers are tracked; a new one replaces the lowest-scored one on probation, never one that conflicted. A conflict is
  recorded only for a publisher already tracked, so cheap keys cannot fill the table with entries that are never replaced.

Known limit: a publisher can behave well for a long time and then lie. Defense is k > 1 with publishers from different operators. Reputation
earned by agreeing does not resist Sybils that echo honest digests (section 11).

### 7.3 Admission and bounds

Keys cost nothing to make, so the consumer's tables are bounded and reserved for publishers that count.

- Only publishers that count open a vote for a new block, digest or snapshot block. A publisher that does not count yet can only join an
  existing vote, at most 32 of them per block, which is how it earns its place.
- Block votes are kept only once a replica exists, at most 100,000 blocks ahead of it, for at most 4,096 blocks; when full, a lower block
  replaces the highest one, so far-ahead votes cannot crowd out the next blocks. One publisher opens at most 1,024 of them.
- At most 16 digests per block and 8 snapshot blocks are kept; those the replica passed are dropped, a publisher opens at most two, and when
  all are taken the least supported, lowest one gives way.

### 7.4 Health

The replica's health replaces the API health checks: lag behind the newest attested block, number of counting publishers, and whether the
last block reached quorum.

## 8. Discovery: DHT

### 8.1 Basis

The DHT is specific to blokli-network. It takes the storage model of draft RFC-0015 (HOPR Distributed Directory, hoprnet/rfc PR #118) as a
reference, without the parts that only serve anonymity. Other DHTs considered are compared in p2p-network-options.md.

- Kept: Kademlia routing over node ids; signed record envelopes with a per-key monotonic sequence; storage nodes accept only a strictly
  higher sequence; TTL-bounded records with refresh; readers query several replicas and keep the highest valid sequence; rate limiting on
  storage nodes; anti-entropy between the replicas of a key.
- Dropped: blinded slots, anonymous STORE/LOAD over HOPR sessions, identical request shapes for reads and writes, the binding of node ids to
  on-chain identities and the per-period random beacon.

Only publishers are DHT members. Consumers are clients: they look up and never store.

- Members serve PING, FIND_NODE, GET_RECORDS and PUT_RECORD on their own ALPN, one request per stream, with k = 20 and three requests in
  flight per lookup. A lookup drops candidates that fail, returns only members that answered, sends at most 60 requests and ends after 30
  seconds.
- A PublisherRecord is signed by the publisher key and by the endpoint key, so anyone can check that both agree to the binding, including
  records received from third parties. A member also accepts a record only from the endpoint it names.
- A peer enters a routing table only by answering our requests or by storing its own valid record, so clients never do. Full buckets keep
  their oldest members; a member is removed after three failed requests in a row. Node ids and addresses reported by other members only
  decide whom a lookup asks next: they never replace the addresses of a known member, only public addresses are dialed unless the operator
  allows private ones, and addresses of a node that fails are forgotten.
- Each peer may send 60 requests per 10 seconds, and connections are closed when idle or slow.
- A member keeps one live record per endpoint, with the highest sequence, and at most 8 records per /24 (IPv4) or /48 (IPv6) source and 64
  from peers seen only through relays; a full source or key makes room by dropping its oldest record. A response carries at most 64 records,
  taken in turn from each source, so one source cannot crowd the others out, and is paged once a chain has more publishers than that.
- Each publisher refreshes its record every 10 minutes with a lifetime of two hours, and joins the gossip topic through up to 8 publishers
  it finds, picked at random. The sequence is the issue time, kept increasing while the process runs.

### 8.2 Keys

- Publisher list for a HOPR network: `H("blokli-network/publishers" || network_id || version)`. Each publisher stores its own
  PublisherRecord under this key; storage nodes keep one record per endpoint under it.
- Snapshot attestations are not stored in the DHT: consumers find every publisher through the publisher list and ask each for its
  attestations, and gossip carries new ones, so a DHT copy would add no source.

### 8.3 Eclipse risk

Without identities bound to the chain, an attacker can pick node ids close to a key and hide records stored under it. Records are signed, so
hiding is possible but forging is not. Mitigations:

- consumers merge DHT results with a built-in seed list and with the publishers they already know from earlier runs;
- lookups start from several unrelated peers;
- any publisher reachable over gossip is a source of PublisherRecords as well, so the DHT is not the only way to find publishers;
- per-source bounds in the record store and fair sampling in responses limit how far one source can hide others' records.

### 8.4 Relationship to iroh discovery

iroh can resolve a node id to addresses through its own discovery services (DNS/pkarr, optionally the BitTorrent mainline DHT). That answers
"where is node X", not "which nodes publish chain Y". The DHT of 8.1 answers both: its members carry their addresses and relay URL, so no
outside service is needed. iroh's DNS/pkarr lookup stays available as an option, which helps when a peer's relay changes between two
refreshes of its DHT entry. The publisher list cannot live in pkarr records on the mainline DHT: a pkarr record has one signer, and every
publisher writes under the same key (p2p-network-options.md 2.3).

## 9. Integration with nodes

The connector in hopr-impls accepts any client that implements the three blokli-client traits (query, subscription, transaction). The p2p
client in blokli-client implements them:

- query and subscription calls are answered from the local replica;
- the node's Safe state (module, owners, threshold, allowance) comes from signed reads (5.5);
- transaction calls, transaction status, and the calls the API answers with a live RPC request rather than from indexed state (native
  balance, token balance, transaction count), go to an HTTP client pointed at one bloklid API;
- calls that the replica cannot answer (module address prediction) are computed locally.

hoprd selects the API client or the p2p client by configuration. When the p2p client is unhealthy, it can fall back to the API. edge-client
uses a subset of the same traits and gets the same client.

A shared protocol crate holds the encoding, digests, messages and signature checks. bloklid uses it to publish, the p2p client to consume.

## 10. Coexistence with the GraphQL API

Publishing is off by default and does not change what the API serves. The indexer calls the publisher after it commits a block and before it
processes the next one; the publisher only reads, and its errors never fail the block. Its derivation does hold indexing for its duration,
bounded to 10 seconds per block and 60 seconds per snapshot. The API remains the only path for transactions and for clients that do not use
the p2p client.

### 10.1 Joining bloklids

A new bloklid takes as long to become useful as a full index of the chain. It shortens that by starting as a consumer, but it does not
publish what it took from the network:

- A quorum is worth something only if its signers derived the state independently. Nothing is checked against the chain, so a signature
  stands for one more independent index. A bloklid that signs state it received adds a signature without adding a check.
- Publishers that copy the quorum would earn reputation for free, which makes the Sybil question of section 11 worse.
- Publishing needs data that snapshots do not carry: the logs table, to name the previous published block (5.2).

Joining runs in three phases:

1. Network-sourced. The bloklid accepts a quorum snapshot and live updates with the consumer rules of section 7, and serves the
   current-state part of the API from that replica, marked as network-sourced. Queries that need history (events, Safe history, balance
   history, subscriptions resumed from an older cursor) are refused in this phase, since published state holds only current state. It does
   not sign, gossip its own updates or join the DHT as a publisher.
2. Catching up. The bloklid indexes the chain in the background.
3. Independent. Once its index reaches a block the replica holds, it derives the state at that block and compares the digest with the
   accepted one. On a match, the API switches to its own index and publishing starts, under the rules of 5.2. On a mismatch, it keeps
   serving the network state, does not publish, and reports the mismatch: either its own index or the quorum is wrong.

```mermaid
stateDiagram-v2
    [*] --> NetworkSourced: start without an index
    state NetworkSourced {
        direction LR
        replica: consumer replica serves current state
        indexing: own index catches up in the background
    }
    NetworkSourced --> Compare: own index reaches a block the replica holds
    Compare --> Independent: digests match
    Compare --> Mismatch: digests differ
    Independent --> [*]: serve from own index, publish
    Mismatch --> Mismatch: keep serving network state, do not publish, report
```

This makes a new bloklid useful sooner and turns its first full index into an independent check of the quorum. It does not make indexing
itself faster. Copying raw logs between bloklids would, but the logs would then need checking against block headers through receipt proofs,
which this design leaves out.

## 11. Open questions

- Whether conflicting attestations from an honest mistake should be forgiven, for example after an operator restart or upgrade (7.2).
- Values of k, the reputation threshold, the probation period and the snapshot interval.
- What reputation is anchored to. Agreeing with accepted blocks earns a place, so Sybils that echo honest digests earn it too; options are a
  pinned set, stake, or proof of independent indexing. k is an absolute count of publishers, not a share of counting weight.
- The gas limit of Safe reads (5.5), and whether reads are limited to standard Safe proxies with an allow-listed singleton.
- Which block a node names for a Safe read on a quiet chain: its replica's block moves only when something published changes, so it can fall
  outside the 720-block window. Publishers could also accept a B with nothing published after it.
- Publishing chain info (reading the grace period from a log or a fixed block), or serving it as a signed read like Safe state.
- A bootstrap source next to the seed list, such as mainline announces or discv5 (p2p-network-options.md 4).
- Balance and nonce lookups need one bloklid API (or an RPC endpoint on the node).
- How long a full index from the start of the chain takes, which decides whether 10.1 is worth its cost.
- Bandwidth of live updates on Gnosis Chain, and the largest message size gossip allows.
- How long snapshots are retained and served.
- Chunked snapshot transfer once the state outgrows one response.
- Whether a bloklid whose logs database was ever written in a confirmation mode other than `finalized` may publish: its stored logs could
  hold blocks that were later reorganized out, which would change the previous block it derives (5.2).
- Two multiaddresses per account, for nodes announcing an IPv4 and an IPv6 address, in a later protocol version.

## 12. References

- `design/p2p-in-practice.md`: how a node and bloklids work together, where each answer comes from, and how to compare both paths.
- `design/p2p-network-options.md`: the DHTs and transports considered, iroh and devp2p among them.
- `design/architecture.md`, sections on IndexerState and the P2P Publisher.
- Draft RFC-0015, HOPR Distributed Directory, hoprnet/rfc pull request 118. A reference for the DHT, not a specification blokli-network
  follows.
- iroh and iroh-gossip documentation.
