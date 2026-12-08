---
type: feature
---

- `lore-proto`: `epic_urc.ExchangeUserTokenForMultiresourceTokenRequest` carries
  `allow_partial_resources` (field 5) so callers can opt into receiving a token for the authorized
  subset of requested resources.
- `lore-transport`: gRPC multiresource token exchanges set `allow_partial_resources` to `true`,
  requesting a token for the authorized subset of requested resources and failing only when none
  are permitted.
