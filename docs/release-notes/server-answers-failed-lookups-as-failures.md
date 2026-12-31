---
type: fix
---

- `lore-server`: Fixed calls answering that what they look up doesn't exist, or that the request is
  wrong, when a read of the server's store failed. They now answer `INTERNAL`, with the cause in the
  server's log, or `RESOURCE_EXHAUSTED` where the store is overloaded, so the client waits and
  retries. What they answered to a failed read:
  - `NOT_FOUND`, in the current API: `BranchGet`, `BranchPush` and `BranchMetadataSet` for the
    branch, `RepositoryGet`, `RepositoryDelete`, `RepositoryMetadataGet`, `RevisionList`,
    `RevisionInfo`, `RevisionTree`, `RevisionDiff`, and the permission checks that read who created
    the repository.
  - `NOT_FOUND`, in the older API: `BranchGet`, `BranchPush` for the branch, `BranchQuery`,
    `BranchDiff`, `BranchMetadataGet`, `RepositoryQuery`, `RepositoryDelete`,
    `RepositoryMetadataGet`, `RevisionList` from a signature, `RevisionStateHistory`, and the same
    permission checks.
  - `INVALID_ARGUMENT`: `BranchMetadataSet` and `RepositoryMetadataSet` for the metadata they name,
    and in the older API `RevisionDescribe` and `RevisionDiff`, and `RevisionList` where it starts
    from a revision's number.
  - OK: `BranchGet` and `BranchQuery` answered a live branch as deleted or without a latest
    revision. `BranchPush` took a branch whose latest revision it couldn't read for an empty one.
    `RepositoryGet`, `RepositoryQuery` and `RepositoryDelete` by ID went on by writing the name
    mapping they couldn't read.
- `lore-server`: Fixed content downloads over HTTP, presigned ones among them, answering `404` when
  the read of the content failed. They answer `500`, and where the store is overloaded `503`, which
  was `500`. `404` says that the content doesn't exist.
