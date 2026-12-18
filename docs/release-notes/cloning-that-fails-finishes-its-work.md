---
type: fix
---

- `lore-revision`: Fixed `lore clone` returning on a failure before the work it had started
  finished. Cloning over a shared store finishes removing the instance registrations whose data
  is missing from the local store or malformed, and sends their events, before it reports a
  failure. Where loading the cloned revision or the branch's metadata fails, cloning finishes
  loading the other first, and reports the revision's failure where both fail.
