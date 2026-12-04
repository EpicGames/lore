---
type: feature
---

- `lore-server`: A replicated store reports how each request to its remote was sent and its
  response arrived, as `urc.store.replicated.request.queue_to_written` (from the request being
  queued for its stream until it has been written), `urc.store.replicated.response.time_to_header`
  (from the request being written until the response's header has arrived) and
  `urc.store.replicated.response.header_to_last_byte`. All three are labelled by client slot,
  opcode and response status. A response slower than `slow_response_threshold_ms` in
  `[immutable_store.replicated]`, or the `replicated` table of a composite store's tier, on any of
  these measures is logged with the connection's congestion window, round-trip time and lost
  packets, rate limited across the process. No response is logged unless it is set.
