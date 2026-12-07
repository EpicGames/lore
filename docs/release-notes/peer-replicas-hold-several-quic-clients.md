---
type: feature
---

- `lore-server`: A QUIC peer replica can hold several clients to its peer, each with its own
  connection, set by `num_clients` under `[immutable_store.composite.replica_factory]` (default 1).
  It applies to every QUIC peer replica: read and write, in this region and in others. A request
  goes to the least busy client, skipping one that is reconnecting. Each client takes its own
  `client_message_buffer` permits, so a peer replica allows up to `num_clients` times
  `client_message_buffer` requests in flight. Peer client metrics, responses and slow-response logs
  carry a `client_slot` label, and peer replicas report a `client.inflight_requests` gauge per
  client and request kind.
