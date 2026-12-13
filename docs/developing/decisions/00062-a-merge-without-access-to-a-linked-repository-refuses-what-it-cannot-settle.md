---
status: accepted
date: 2026-12-11
---

# ADR-00062: A merge without access to a linked repository refuses what it cannot settle

## Context and Problem Statement

A user a linked repository refuses can still merge the parent. Where both branches moved a link to
that repository, the merge cannot merge the linked repository, and cannot read it to work out what
either pin holds. It used to fail with `Not authorized` after staging, leaving the merge pending,
and `resolve mine` then dropped one branch's linked changes without a word.

Settling such a link without reading the repository means keeping one branch's pin, and the merge
records the other branch as merged all the same. Its linked changes are then never incoming again,
and the merged branch's revision becomes the base later diffs compare against: a branch that kept
its own pin through a merge of main differs from that base by reverting main's linked changes.

What does a merge do with a link to a repository the caller cannot read?

## Decision Drivers

- Nothing either branch did through a link is lost, with no later merge to rely on.
- The caller learns nothing of a repository they cannot read: no mount path, no repository id.
- One-sided changes, the common case for a branch made from main, keep merging.

## Considered Options

- Settle one-sided changes, refuse two-sided ones before staging.
- Keep this branch's pin, and let a later merge by a user with access catch up.
- Keep this branch's pin, and record a hint or an owed merge for that later merge.
- Take the merged branch's pin.
- Hold a link conflict for the user to resolve.
- Merge the linked repository on the user's behalf, through a service with access.

## Decision Outcome

Chosen option: "settle one-sided changes, refuse two-sided ones before staging", because it is the
only option that loses nothing without a later merge, and it tells the caller nothing about the
repository.

Without access to a linked repository, a merge:

- keeps this branch's pin where only this branch changed the link;
- takes the merged branch's row and pin where only it changed the link, at every mount of the
  repository, from the merged branch's mount nodes, with no read;
- lands a link the merged branch adds at its pin;
- is refused, as `NotAuthorized` (FFI code 17), before anything is staged, where both branches
  changed a link to the repository, one removed it and the other moved it, this branch holds a
  mount of it the merged branch moves away from, or a folder on one side is a link to it on the
  other. The refusal names no link and no repository, and fails the whole merge, the
  links the caller can read included.

A merge by a user with access to the repository is unchanged.

### Consequences

- Good, because a merge without access never drops linked work, and never leaves a merge pending.
- Good, because a branch whose merge of main went through holds main's pins, so its diff against
  main carries only its own linked changes.
- Bad, because a user without access cannot merge a branch where someone with access also changed
  the link, and has to ask someone with access to run the merge.

## Pros and Cons of the Options

### Keep this branch's pin, and catch up later

- Good, because the merge never blocks.
- Bad, because a later merge sees the parent recording the branch as merged, so the incoming pin is
  never an incoming change again, and nothing makes a merge with access run at all.
- Bad, because until it does, the branch's diff against the merged-in revision reverts that
  revision's linked changes.

### Keep this branch's pin, with a hint or an owed-merge record

- Neutral, because it makes the debt visible, but something with access still has to pay it.
- Bad, because an owed-merge record is new stored state carried through later merges.

### Take the merged branch's pin

- Bad, because it drops the linked work only this branch's pin held, and leaves the link pinned off
  the branch it follows.

### Hold a link conflict

- Bad, because the caller cannot resolve it without reading the repository, and showing it names the
  mount.

### Merge on the user's behalf

- Good, because the user is never blocked where the linked merge is clean.
- Bad, because it needs a service with write access to every linked repository, an endpoint, and
  cleanup when the parent's merge is aborted. It can come later, on top of the refusal.

## More Information

- [ADR-00054](00054-one-pin-per-linked-repository.md): one pin holds every mount of a repository,
  which is why one mount the merge cannot move refuses the merge.
- System design §22.5 states the rule.
