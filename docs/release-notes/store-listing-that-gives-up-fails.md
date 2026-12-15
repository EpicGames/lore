---
type: fix
---

- `lore-server`: Fixed `BranchList` returning only part of a repository's branches, with no error,
  when the DynamoDB mutable store gave up listing part way, such as when a page stayed throttled
  past its retries. The call now ends with `RESOURCE_EXHAUSTED` for a throttled listing and
  `INTERNAL` for any other failure, and so does a repository list the server answers from its own
  store.
