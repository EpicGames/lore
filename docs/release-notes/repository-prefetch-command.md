---
type: feature
---

- `lore-client`: `lore repository prefetch <file>` fetches a revision's tree and the content of
  the files an access recording names into a local store, and returns when the fetch ends.
  `--all` fetches the content of every file in place of a recording. Inside a repository instance
  the command fetches into the instance's store and keeps to its view filter, and `--all` also
  fetches what the instance's layers mount. With `--url <url>`
  it fetches into the shared store for that remote URL, or the one `--shared-store-path` names,
  and creates the store if it doesn't exist. `--branch` and `--revision` choose the revision,
  which defaults to the latest on the remote. The command prints the first 30 items that fail
  to fetch with a cause of their own, then says once that more are failing and counts the rest.
  An item that fails for a cause already printed, as a path below a link that failed to load,
  is counted and not printed. The command exits with the error code of its highest-severity
  failure. A recording it can't read fails
  the command, where `lore clone --prefetch` only warns.
- `lore`: `lore_repository_prefetch` and `lore_repository_prefetch_async` run a prefetch from the
  C API, and report it with the events `LORE_EVENT_REPOSITORY_PREFETCH_BEGIN`, `_PROGRESS`,
  `_ITEM_FAILED` for each of the first items that fail with a cause of their own,
  `_MANY_FAILED` once more of those have failed than are reported one by one, and `_END`, which
  counts every failed item.
