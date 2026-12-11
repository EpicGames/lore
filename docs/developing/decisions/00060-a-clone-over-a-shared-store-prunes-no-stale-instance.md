---
status: accepted
date: 2026-12-07
---

# ADR-00060: A clone over a shared store prunes no stale instance

## Context and Problem Statement

Instances over a shared store register themselves in its mutable store, each with its current
branch, current revision and staged state. A registration is stale where the path it names is
gone, holds no checkout, or holds another instance, as the machine that looks finds it.
`lore repository instance prune` removes stale registrations with that state, and a clone over a
shared store ran the same prune in the background.

A path is judged from one machine. An instance in another container or on another machine over the
same store, or on a volume that isn't mounted, reads as stale from here while it is in use there. A
clone then discarded its state without anyone asking, and the instance failed with
`anchor branch is missing`.

When does Lore remove a stale registration?

## Decision Drivers

- No command discards the state of an instance whose path it can't see unless the user asked
  for that.
- A registration whose data is lost names no instance, and every listing warns of it until it is
  removed.
- A user needs a way to see what a prune removes before it removes it.

## Considered Options

- A clone keeps pruning, with a stricter test of what is stale.
- A clone removes lost registrations only, and an explicit prune removes stale ones.
- Nothing removes a registration automatically, lost ones included.

## Decision Outcome

Chosen option: "A clone removes lost registrations only, and an explicit prune removes stale
ones", because no test run on one machine tells an instance that is gone from one that machine
doesn't see, and a lost registration holds no state to discard.

- A clone over a shared store runs `remove_lost_instances` (`lore-revision/src/instance.rs`), which
  never classifies a registration by its path. It removes each registration whose data is missing
  from the local store or malformed, and registers the cloning instance again where it has no
  registration, as the prune did.
- `lore repository instance prune` keeps its behaviour. Its help, its output and the how-to say
  that it discards the state of an instance in use where this machine doesn't see it.
- `lore repository instance prune --dry-run` reports each registration it would remove and removes
  none. The CLI words its output as what it would do.

### Consequences

- Good, because a clone no longer discards the state of an instance it can't see.
- Good, because the one command that discards that state says so and can be previewed.
- Bad, because stale registrations stay listed until someone prunes, and nothing bounds their
  number.
- Bad, because an explicit prune still removes an instance in use elsewhere. The user is warned,
  not stopped.

## Pros and Cons of the Options

### A clone keeps pruning, with a stricter test of what is stale

- Good, because the list stays short without anyone pruning.
- Bad, because a missing path is the same evidence for a deleted instance and for one in another
  mount namespace, so no stricter test separates them.

### Nothing removes a registration automatically, lost ones included

- Good, because the rule is the simplest to state.
- Bad, because every command that lists instances warns of each lost registration until a prune,
  and the cloning instance stays unregistered where its own registration was lost.

## More Information

This decision settles what a clone and a prune remove. It doesn't settle the other two places
that remove a registration whose path holds another instance.

When this decision was made, registering an instance retired a registration that another instance
had left at the same path, and so did a branch lookup that found the path holding another
instance. That carried the same hazard for two instances that use one path where each sees only
its own, such as containers that each mount a volume at the same path over one store: the later
one discarded the state of the earlier.
