---
status: accepted
date: 2026-12-09
---

# ADR-00061: Only a prune or a delete removes an instance registration

## Context and Problem Statement

[ADR-00060](00060-a-clone-over-a-shared-store-prunes-no-stale-instance.md) stopped a clone over a
shared store pruning stale instances, and left two removals in place. Registering an instance
removed every other instance registered at the same normalized path. A writer that read the
instance list, as a branch switch or a sync does, removed a registration whose path held another
instance.

Both judged by path, and a path names one directory only on one machine. Two containers that each
hold a checkout at `/workspace` over one store register two instances at one path. The later
clone discarded the current branch, current revision and staged state of the earlier instance, and
either one's branch switch discarded the other's. The instance that lost its state failed with
`anchor branch is missing`.

A registration holds an instance ID, a path and a creation time. Nothing in it tells an instance
that was replaced at a path from one in use where the path names another directory.

When does Lore remove the registration of an instance other than the one a command runs on?

## Decision Drivers

- No command discards the state of an instance unless the user asked for that.
- The registration format and what identifies an instance stay as they are.
- The rule is one a user can state.

## Considered Options

- Only an explicit prune or delete removes a registration.
- A command that replaces a checkout removes the registration it replaced.
- A registration records the machine or namespace that made it.

## Decision Outcome

Chosen option: "Only an explicit prune or delete removes a registration", because it is the one
rule that needs no evidence Lore doesn't hold, and it is the rule ADR-00060 set for a path that is
missing or holds no checkout.

- `register_instance` (`lore-revision/src/instance.rs`) leaves other registrations at its path in
  place. It still refuses a path where a virtual instance is registered.
- `reconcile_instances` retires a registration only for `instance_prune`. `instances_on_branch`
  and `instance_list` retire none.
- An instance replaced by `lore repository create --force`, by cloning again at its path, or by
  `lore repository instance move` or `lore repository update-path` onto a path with a registration
  left behind, stays listed as `(superseded)` until a prune.

### Consequences

- Good, because two instances at one path over a store each keep their state through the other's
  clone, branch switches and list reads.
- Good, because the rule for every stale registration is now the same.
- Bad, because a workflow that clones again at one path adds a registration each time, and nothing
  bounds their number. Each one costs every reader of the list a blob read and a check of its
  path, and costs a registration at that path a lookup of its external directory.
- Bad, because a registration left at a path is checked for a virtual instance each time another
  instance registers there. While the external root is unavailable that check can't be answered,
  so a create, a clone or an update of the path there is refused until the root is back or the
  leftover is removed.
- Bad, because the remedy is a prune, and a prune is unsafe exactly where two instances share a
  path: each reads the other as superseded, so neither can prune without discarding the other's
  state. Such a store has no safe way to trim its list.

## Pros and Cons of the Options

### A command that replaces a checkout removes the registration it replaced

- Good, because `create --force` and a clone into a directory that holds a checkout keep the list
  short.
- Bad, because the command has to read the `.lore/instance` it replaces before it removes it, and
  hand that ID to the registration, through every command that registers.
- Bad, because a second rule for when a registration is removed is harder to state and to test.

### A registration records the machine or namespace that made it

- Good, because it tells a replaced instance from one in use elsewhere.
- Bad, because it changes the registration format and what identifies an instance, and no value
  names a mount namespace on every platform.

## More Information

[ADR-00060](00060-a-clone-over-a-shared-store-prunes-no-stale-instance.md) settles what a clone
and a prune remove, and describes the two other removals as they were when it was made. This
decision settles them.

The instance move proposal (`docs/proposals/2026-10-19-instance-move-and-delete.md`) says that
recording a new path retires any registration another instance left there. It no longer does: that
registration stays, listed as superseded. The revision graph proposal
(`docs/proposals/2026-10-23-low-level-revision-graph-api.md`) says that the file-system lookup of
the instances on a branch retires the registrations it finds contradicted. It retires none.

`recover_instance_id` still recovers a lost instance ID as the newest registration at the path,
so over a path two instances share it can recover the other's. This decision leaves that as it
is.
