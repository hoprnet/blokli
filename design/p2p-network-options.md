# blokli-network: DHT and transport options

Status: draft. It records blokli's implementation choices for blokli-network; the RFC (draft RFC-0017) is independent of transport and
directory and does not make these choices. It compares the DHTs that could serve the network's different discovery needs, and two transport
stacks: iroh, which blokli uses, and devp2p, the stack of Ethereum execution clients. [p2p-network.md](p2p-network.md) describes what is
built; RFC-0015 and the other documents cited are references, not specifications blokli-network follows.

## 1. What has to be found or stored

"The DHT" covers several needs that different systems answer well or badly. Keeping them apart avoids choosing one system for all of them.

| Need                     | Question it answers                                    | Size and churn                                                | Who writes                          |
| ------------------------ | ------------------------------------------------------ | ------------------------------------------------------------- | ----------------------------------- |
| N1. Addressing           | Where is endpoint X now (addresses, relay)?            | One small record per endpoint, changes with the network       | The endpoint itself                 |
| N2. Membership           | Which publishers serve chain C, version V?             | A set of records under one shared key, a few to a few hundred | Every publisher, under the same key |
| N3. Small signed records | Chain info, a publisher's record with sequence and TTL | Small, rarely changing                                        | One signer per record, or a quorum  |
| N4. Bootstrap            | Who do I ask first, without a HOPR-run endpoint?       | A handful of reachable peers                                  | Anyone                              |
| N5. State                | Snapshots, attestations, updates                       | Large, every block                                            | Publishers                          |

N5 is not a DHT question: snapshots and updates travel over gossip and the sync protocol, and snapshot attestations are not stored in the
DHT (p2p-network.md 8.2). The comparison below covers N1 to N4.

## 2. DHT options

### 2.1 The candidates

- **A. Own Kademlia on an iroh ALPN** (blokli's choice). Publishers are the only members; records are signed by the publisher key and the
  endpoint key, with a sequence and a TTL; storage keeps one record per endpoint under the publisher-list key, with per-source bounds.
  RFC-0015 is the reference for its storage model.
- **B. BitTorrent Mainline DHT with pkarr** (BEP 44 mutable items). The largest public DHT, millions of nodes. pkarr stores one small signed
  record (about 1000 bytes) under an Ed25519 public key. iroh offers it as opt-in address lookup (`iroh-mainline-address-lookup`).
- **B'. Mainline announces** (BEP 5, `announce_peer`/`get_peers` on an info hash such as H(chain, version)). Anyone can announce under a
  shared key; the answer is a list of IP and port pairs, with no identity or signature.
- **C. n0 DNS and pkarr servers**, iroh's default address lookup. Signed records, resolved over DNS from servers run by n0 (or self-hosted).
- **D. discv5**, Ethereum's node discovery. Kademlia over UDP with encrypted packets; each node publishes an ENR, a signed record
  (secp256k1, with a sequence) that can carry custom fields. The consensus layer finds peers with a property by walking the DHT and
  filtering ENRs. Topic advertisement, a way to register under a shared topic, is in the spec but is not finalized or widely deployed.
- **E. DNS discovery lists** (EIP-1459): a signed tree of ENRs published in DNS TXT records by one operator.
- **F. libp2p Kademlia** with provider records (`ADD_PROVIDER`/`GET_PROVIDERS`), listed for completeness. It answers N2 directly, but brings
  libp2p back, which blokli-network moves away from.
- **G. No DHT**: a seed list in the software, plus publisher records passed along over gossip (peer exchange).

### 2.2 Comparison

|                          | N1 addressing        | N2 membership                                                          | N3 signed records                        | N4 bootstrap                                | Eclipse and Sybil exposure                                                  | Runs on                             |
| ------------------------ | -------------------- | ---------------------------------------------------------------------- | ---------------------------------------- | ------------------------------------------- | --------------------------------------------------------------------------- | ----------------------------------- |
| A. Own Kademlia          | yes                  | yes, one record per publisher under a shared key                       | yes                                      | needs seeds or B'/D                         | small network: nodes placed next to a key can hide records (not forge them) | iroh                                |
| B. Mainline + pkarr      | yes, built into iroh | no: one signer per key                                                 | yes, one signer, about 1000 bytes        | yes, public network                         | large network, but a single key can still be targeted                       | UDP, separate from iroh connections |
| B'. Mainline announces   | no                   | as IP and port only, unsigned                                          | no                                       | yes                                         | anyone can fill the list; answers must be checked by connecting             | UDP                                 |
| C. n0 DNS/pkarr          | yes, default         | no                                                                     | one signer                               | depends on n0 or own server                 | trust in the server's availability, not its content                         | DNS, HTTPS                          |
| D. discv5                | yes, through ENR     | by filtering ENRs; slow if publishers are a small share of the network | in ENR fields, small (300 bytes per ENR) | yes, if joined to Ethereum or Gnosis discv5 | large network if shared; a dedicated one is as small as A                   | UDP, secp256k1 keys                 |
| E. DNS lists             | yes                  | yes, curated                                                           | yes                                      | yes                                         | one operator decides membership                                             | DNS                                 |
| F. libp2p Kademlia       | yes                  | yes, natively                                                          | yes                                      | needs seeds                                 | as A                                                                        | libp2p                              |
| G. Seeds + peer exchange | through iroh         | yes, once one publisher is reached                                     | yes, over gossip                         | the seed list only                          | the seed list is a fixed point of trust                                     | iroh, nothing extra                 |

### 2.3 Reading the table

- No single system fits every need. Mainline and the n0 servers are good at N1 and are already part of iroh; neither stores many writers
  under one key, which N2 needs. Since the own DHT is needed for N2 anyway, it can carry N1 too, by giving each member's relay URL next to
  its addresses, which removes the dependency on n0's servers.
- N2 is what the own DHT (A) is for. Its weakness is size: with tens of publishers, an attacker with a few nodes near the key can hide
  records. Hiding is countered by asking several members and by peer exchange over gossip (G), both cheap; forging is excluded by
  signatures.
- N4 can be shared with a large network without trusting it: Mainline announces (B') or discv5 (D) can hand out candidate peers, which are
  then checked by connecting and verifying their PublisherRecord. That removes the dependency on a HOPR-run seed list without moving N2 onto
  them.
- discv5 is attractive mainly through its keys: ENRs use secp256k1, the curve of chain keys, which would make a later binding of publishers
  to on-chain identities natural. That binding is a non-goal of the first version.

### 2.4 Proposal

- N1: the own DHT (A): each member carries its addresses and relay URL. iroh's address lookup (n0 DNS, Mainline) is opt-in.
- N2 and N3: the own DHT (A), with peer exchange over gossip (G) as a second source.
- N4: seed list plus one large public network for candidate peers, Mainline announces (B') or discv5 (D); to be decided.

## 3. Transport: iroh or devp2p

### 3.1 The stacks

- **iroh**: QUIC connections addressed by an Ed25519 endpoint id, TLS 1.3 with raw public keys, hole punching with relays as fallback,
  protocols multiplexed by ALPN. Companion crates: iroh-gossip (HyParView membership, PlumTree broadcast), address lookup over DNS/pkarr or
  Mainline. Maintained by n0, version 1.x. HOPR plans to replace libp2p with it, and blokli-network is where it is tried first.
- **devp2p**: the Ethereum execution-layer stack. RLPx sessions over TCP with an ECIES handshake and secp256k1 node keys, capability
  negotiation for subprotocols (eth, snap), discovery with discv4 or discv5 and DNS lists. In Rust it is available through reth's networking
  crates (reth-network, reth-eth-wire, reth-discv4, reth-discv5) and Sigma Prime's discv5 crate.

### 3.2 Comparison

|                               | iroh                                                                   | devp2p                                                                                                         |
| ----------------------------- | ---------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| Identity                      | Ed25519 endpoint id, separate from chain keys                          | secp256k1 node key, the curve of chain keys                                                                    |
| Connections                   | QUIC over UDP, streams per request                                     | TCP with RLPx framing, one session per peer, subprotocol messages                                              |
| NAT                           | Hole punching, relay fallback; works behind home routers without setup | No hole punching or relays; a node needs a reachable port, or only dials out                                   |
| Broadcast                     | iroh-gossip, built in                                                  | None generic: each subprotocol announces and floods on its own; a broadcast tree would be written from scratch |
| Request and response          | One stream per request on a dedicated ALPN                             | Request ids inside a subprotocol, messages up to 16 MiB                                                        |
| Discovery                     | Address lookup (N1) only; membership is ours to build                  | discv4/discv5 and DNS lists, a mature N1 and N4                                                                |
| Encryption and authentication | TLS 1.3, peer authenticated by its endpoint id                         | ECIES handshake, peer authenticated by its node key                                                            |
| Browsers and mobile           | Runs in browsers over relays                                           | Not in browsers; reth crates follow reth's release cadence and pull a large dependency tree                    |
| Ecosystem fit                 | HOPR's planned transport; the node network can join later              | Ethereum and Gnosis clients; publishers could sit next to the execution client operators already run           |

### 3.3 Reading the table

- devp2p's strengths are discovery and the alignment of its keys with chain keys. Its weaknesses are exactly what blokli-network needs most
  from the transport: reaching nodes behind NAT, and broadcasting every block to many consumers. Both would have to be built on top of it.
- iroh brings NAT traversal and broadcast, and matches the transport HOPR is moving to; discovery beyond addressing is ours to build, which
  the own DHT does.
- The two can be mixed where it helps: discv5 is a separate crate and can run next to iroh, advertising an iroh endpoint id in an ENR field,
  for N4 only.

### 3.4 Proposal

Keep iroh as the transport. Evaluate discv5 (or Mainline announces) for bootstrap alone, as in 2.4, and revisit devp2p only if binding
publishers to chain keys or running next to execution clients becomes a goal.

## 4. Open questions

- Bootstrap source next to the seed list: Mainline announces, discv5 on Gnosis's network, or neither.
- Whether a dedicated DHT of tens of members is acceptable against eclipse, given peer exchange and several lookups, or whether N2 needs a
  larger shared network.
- Whether publisher identities are ever bound to chain keys; if so, secp256k1 in records (as ENRs do) is worth planning early.

## 5. References

- iroh address lookup, DHT address lookup: https://docs.iroh.computer/concepts/address-lookup,
  https://docs.iroh.computer/connecting/dht-address-lookup
- BEP 5 (DHT protocol) and BEP 44 (storing arbitrary data in the DHT), bittorrent.org.
- Node Discovery Protocol v5 specification: https://github.com/ethereum/devp2p/blob/master/discv5/discv5.md
- Discovery advertisement efficiency, ENR attributes against topic advertisement:
  https://ethresear.ch/t/comparing-discovery-advertisement-features-by-efficiency-enr-attributes-and-topic-advertisement/7448
- discv5 Rust crate: https://docs.rs/discv5; reth discv5 wrapper: https://reth.rs/docs/reth_discv5/index.html
- EIP-1459, node discovery via DNS.
- Draft RFC-0015, HOPR Distributed Directory, hoprnet/rfc pull request 118 (reference only).
