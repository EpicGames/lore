---
type: fix
---

- `lore-server`: Fixed a large branch push opening as many store connections at once as it had new fragments to verify.
  Each push now has at most 4,096 fragment lookups in flight, and a push that reaches the limit starts each further
  lookup as an earlier one finishes. The new `feature.branch_push_max_fragment_lookups_in_flight` setting changes the
  limit; each push has a limit of its own, so concurrent pushes add up. The
  `lore.branch_push.peak_fragment_lookups_in_flight` histogram never exceeds the limit.
