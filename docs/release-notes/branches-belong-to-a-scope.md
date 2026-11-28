---
type: feature
---

- `lore-server`: every branch belongs to a scope, which the server assigns when it creates the branch, a restore of an
  archived branch included. `lore.revision.v1.BranchCreateRequest` gains `scope`, the id of a live scope of the
  repository for the branch to join; an unknown or archived scope is refused with `FAILED_PRECONDITION`, and a value
  that isn't 16 non-zero bytes with `INVALID_ARGUMENT`. A create that names no scope, a create through `urc.rpc` and a
  branch's first push included, puts a new branch in the scope of its parent, or of the nearest branch among the first
  64 of its stack that the server holds, and a root branch, or one whose stack holds none of those, in the default
  scope. A create that restores an archived branch puts it in the scope it names, and keeps the branch's scope where it
  names none. The branch's metadata holds the scope's id under the read-only key `scope` where it isn't the default
  scope, and `lore.model.v1.Branch` gains `scope`, which carries it in every `lore.revision.v1` create, get, list and
  delete response. Nothing enforces scopes yet. A server that predates the request's `scope` ignores it, and the branch
  is in the default scope, so upgrade every server, including the peers a server forwards `BranchCreate` to, before
  clients name scopes.
- `lore-client`: `lore branch create --scope <id|name>` creates the branch in a live scope of the repository. It asks
  the remote for the scope, so it needs the remote, and fails before it creates the branch for a scope the remote
  doesn't hold, or a name that names no live scope, with `NotFound` (79), and for an archived scope named by ID with
  `InvalidArguments` (3). With `--id` naming an archived branch, it restores the branch in the scope `--scope` names,
  and without `--scope` the branch keeps its scope. The branch's local metadata records the scope, and the push that
  creates or restores the branch on the server names it. Where the scope was archived since, the server refuses that
  push, which fails with `Internal` (255), and the branch reaches the server once the scope is restored. The first push
  of a branch created without `--scope` records in the branch's local metadata the scope the server assigns it, which
  the server answers where it isn't the default, so `lore branch info` shows it offline too. `--scope default` puts a
  branch in the default scope whatever its parent's scope. Without `--scope`, `lore branch create` prints the scope the
  branch inherits from its parent, which it reads from the instance alone and so prints offline too. It asks the remote
  for the name of a scope other than the default, and prints the ID alone where the remote can't answer, as offline.
  `lore branch info` shows the branch's scope: the one the server holds once the server has the branch, and until then
  the one `--scope` named or the one it inherits. Push a branch created with `--scope` before the branches created off
  it: a branch the server creates takes the scope of the nearest branch of its stack the server holds, and keeps it.
- `lore-client`: scopes need an updated server. Against a server that predates scopes, `lore branch create --scope`
  fails with `NotSupported` (9). A server that predates scopes ignores the scope a push names, so a branch created with
  `--scope` whose first push reaches such a server, or a server that forwards its create to one, lands in the default
  scope there, where it stays. `lore branch info` that reaches the server after the push shows the scope the server
  assigned.
- `lore-capi`: `lore_branch_create` and `lore_branch_info` send `LORE_EVENT_BRANCH_SCOPE`, a
  `lore_branch_scope_event_data_t` with the branch, the ID and the name of its scope, and `inherited`, set where the
  branch isn't on the server yet and the scope is the one it inherits. The name is `default` for the default scope, and
  empty where it isn't known, as offline, or for an archived scope. They send none where the local store fails to read
  the scope of a branch the server doesn't hold yet.
- `lore-capi`: `lore_revision_graph_branch_create` creates the branch in the scope `scope` names by its ID, which the
  remote must hold live: one it doesn't hold or holds archived fails with `InvalidArguments` (3) before anything is
  created, and so does a scope named where the call doesn't create the branch at the remote. A named scope against a
  remote that predates scopes fails with `Internal` (-1). A zero `scope` leaves the remote to have the branch inherit
  its scope. The local store records the named scope, or else the scope the remote assigns, which the remote answers
  where it isn't the default.
