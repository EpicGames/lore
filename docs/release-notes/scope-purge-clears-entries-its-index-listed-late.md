---
type: fix
---

- `lore-server`: Fixed a scope purge on a DynamoDB lock store leaving behind an entry written
  shortly before the purge listed the scope, which the store's eventually consistent scope index
  hadn't listed yet. The purge waits eight seconds once it has cleared what the index listed, lists
  the scope again and clears what it finds before it removes the scope. The eight seconds are a
  measured delay, not a bound, so the second listing is best effort.
