---
type: improvement
---

- `lore-aws`: Concurrent puts of the same new fragment hash to one server share a single S3 upload and fragment state write on the AWS immutable store, and each put still records its own association. A put that restores obliterated content still uploads on its own. Puts of a hash that overlap an upload in flight send no `PutObject` of their own, which reduces S3 `SlowDown` throttling on hot keys during bursts of identical content. `urc.store.immutable.aws.shared_writes` counts these shared writes by `role` and `context`: for `put`, `leader` is a put of new content that started the upload and `follower` one that shared an upload in flight. Puts that restore obliterated content are not counted.
