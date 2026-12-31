---
type: fix
---

- `lore-server`: Fixed the server acting as if data didn't exist when a read of its store failed. A
  failed read now answers `INTERNAL`, with the cause in the server's log, or `RESOURCE_EXHAUSTED`
  where the store is overloaded, so the client waits and retries. A record that was read and is
  damaged is still left out of a branch or repository list, and the content of a damaged linked
  folder out of a tree, with a warning in the server's log. Before, with a failed read:
  - `BranchDelete` of a live branch whose metadata it couldn't read answered that the branch was
    deleted or didn't exist, so `lore branch archive` reported it archived. It archived a default
    branch that has a branch point, where it couldn't read which branch is the default. On a server
    that stores causal locks, the check for the branch's locks keeps answering `UNAVAILABLE` to a
    failed read. A throttled read of the branch's metadata, there and in the causal lock requests
    other than an acquisition, answers `RESOURCE_EXHAUSTED`, where it answered `UNAVAILABLE`.
  - `BranchCreate` in a named scope created the branch without checking whether the parent is a
    personal branch.
  - `RepositoryCreate` and `RepositoryRename` took a name that another repository holds for a free
    one. The create left a stray repository record, and the rename changed the name at the
    authorization service before it failed.
  - `BranchPush` answered `NOT_FOUND` for a pushed revision it couldn't read, so the client created
    the branch again, and `FAILED_PRECONDITION` naming a missing fragment for one the server holds
    and couldn't read.
  - `BranchList` and `RepositoryList` answered without the entries they couldn't read.
  - `RevisionTree` answered a linked folder it couldn't read as empty, and its link as pinned.
  - `RevisionList` answered a page without the cursor of the newer page, or with one that points
    into another branch. It answers no cursor where the record that names the newer page's branch
    doesn't exist or is damaged.
- `lore-server`: Fixed `BranchDelete` of the older API not answering `NOT_FOUND`, as
  `lore.revision.v1` does, for a branch whose metadata the store doesn't hold.
- `lore-server`: Fixed a server with a durable store answering an internal failure of the store's
  read as content that doesn't exist, as it did content whose state record in DynamoDB doesn't
  decode.
- `lore-client`: Fixed `lore branch archive` and `lore branch create` archiving or creating a branch
  without a check whose read failed, or answering that the branch doesn't exist, and
  `lore_revision_graph_branch_archive` archiving one without its default-branch check. They report
  the failed read of the branch's or its parent's metadata, and the archive that of the
  repository's: a read of the local store that failed offline or without a remote, or a fetch of
  metadata the local store lacks from a remote that can't be reached or refuses. They still go on
  where the local store doesn't know which metadata to read and the remote doesn't answer.
- `lore-client`: Fixed commands reporting a branch without a revision as missing where its metadata
  failed to read, and a branch's metadata as missing where it failed to read offline or without a
  remote. They report the failed read. Repository metadata without a value it requires is an
  internal error, where it was a missing file, and a failed read of the names of a repository from
  an early Lore version reports its own error, where it was an internal one.
