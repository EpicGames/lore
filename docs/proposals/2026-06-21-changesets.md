---
lep: 2026-06-21-changesets
title: Changesets
authors:
  - Mattias Jansson
status: Draft
created: 2026-06-21
updated: 2026-12-17
discussion: https://github.com/EpicGames/lore/pull/74
replaces: 2026-05-03-modified-file-tracking
---

# Changesets

## Summary

This proposal lets a single Lore instance carry several ongoing streams of work in one working tree. It introduces the
**changeset**: a set of changes kept as its own strictly linear history, which reduces to a single net change, applied
on top of the branch the instance is on. A developer can **attach** a changeset to materialize its changes in the
working tree, **detach** it to park them off-disk, keep several attached at once, have Lore commit their work onto a
changeset automatically as they edit, and move a changeset as a unit — committing it and pushing it onto the current
branch's latest, or switching to another branch to commit it there. Neither committing nor pushing waits for a sync:
committing puts the changeset in the instance's push queue, under the work still in progress, and pushing lands the
queue on the remote latest while the instance stays on the revision it's on, so on a busy branch a developer commits one
changeset after another and keeps building on their own committed changes without taking in everyone else's. The
changeset folds two mechanisms Lore has today — marking files dirty and staging to choose what to commit — into one
concept, and on that foundation adds what Lore has never had: committing in-progress work automatically, several
changesets in one working tree and first-class conflict handling. One mechanism thereby covers needs that today go unmet
or take separate, partial workarounds: automatic backup of work, several streams in flight at once, committing onto a
busy branch without syncing after each commit, carrying work across branch switches, deferring a conflict to resolve
later, toggling changes on and off, and picking up in-progress work on another machine.

## Motivation

A developer working in a Lore repository rarely has just one thing in flight. Over a single sitting, one working tree
accumulates an urgent fix started on top of a half-finished feature, a broad rename touching dozens of files beside a
couple of unrelated one-line corrections, a debug line kept only for local troubleshooting, and a second attempt at a
function whose fate is undecided. These are distinct streams of work. Each is destined to become its own revision, on
its own schedule and often on its own branch — and some are never meant to be committed at all.

Lore gives a repository instance a single current branch and a single working tree, and every local modification in that
tree collapses into one undifferentiated set. Lore knows *that* a file changed, not *which* stream the change belongs
to. The moment a developer is doing two things at once, that single set stops matching how they think about their work,
and the cost shows up in several ways:

1. **Concurrent streams can't be kept apart while in progress.** There's nowhere to say "these changes are the fix,
   those are the feature." The grouping lives only in the developer's memory, and they must reconstruct it when
   committing. When two streams touch the *same* file — a feature edit and a debug print three lines apart — even a
   file-by-file sort can't separate them; the boundary the developer cares about is sometimes a hunk.

2. **Setting a stream aside means losing it or freezing everything.** To get one stream out of the way, a developer must
   either commit it onto the branch before it's ready, or move every stream at once: switching branches carries all
   in-progress work to the other branch, and a forced switch drops all of it ([system design,
   §15.6](../explanation/system-design.md#156-dirty-across-operations)). There's no way to park one stream while the
   others stay live and editable.

3. **Moving a stream to another branch is manual reconstruction.** Work often starts on the wrong branch, turns out to
   belong on a new branch, or needs to land on a specific existing one. A switch takes all in-progress work along, so
   redirecting one stream onto a different branch while the others stay means re-deriving and re-applying its changes by
   hand, and nothing keeps track of which changes made up the stream.

4. **In-progress work can be lost, and is trapped on one machine.** Until a developer commits, a stream exists only as
   uncommitted working-tree state, vulnerable to loss, with no earlier state of it to go back to — and it stays on the
   one machine it was typed on, neither backed up off-machine nor reachable from the developer's other machines.

5. **The only real separation moves the work out of the tree.** Keeping streams genuinely apart today means separate
   branches or separate instances. Both separate work in *time* (you switch between them) or in *physical space on disk*
   (a second instance to manage) — neither lets several streams stay co-resident, visible, and editable in the *same*
   tree at once, which is exactly where the work is happening. And each workaround is itself overhead to run and keep
   track of: branches to name and switch, instances to clone and manage.

6. **There's no way to toggle changes in and out.** Developers routinely want to test a combination of in-progress
   changes, switch one out to isolate a problem, or keep a debug print or local utility tweak around indefinitely
   without it ever shipping. Today a change is either present in the working tree or discarded; there's no durable,
   switchable on/off state for a set of changes.

7. **On a busy branch, committing one stream means taking in everyone else's.** On a branch that many developers commit
   onto, such as a main branch, the latest moves between any two of one developer's commits. Lore refuses `lore commit`
   once the branch's latest has moved past the instance's revision (the `BranchAdvanced` check in
   [`lore-revision/src/commit.rs`](../../lore-revision/src/commit.rs)), so committing a finished stream means syncing
   first, every time: the sync brings in every revision the branch gained, not just the developer's own, and leaves
   their remaining streams on a tree they haven't built or tested. `lore push --fast-forward-merge` puts that off for
   one commit only. The server merges a revision made on an older revision into the branch's latest, writing a merged
   revision whose parents are the latest and the pushed revision (`try_fast_forward_merge` in
   [`lore-server/src/grpc/handlers/branch_push.rs`](../../lore-server/src/grpc/handlers/branch_push.rs)), and leaves the
   instance on the revision it committed, with the branch's local latest set to the server's merged revision
   ([`lore-revision/src/branch/push.rs`](../../lore-revision/src/branch/push.rs)), so the next `lore commit` is refused
   the same way, and each such commit adds a revision with two parents to the branch. Many teams sync an instance only
   to revisions a build machine has produced artifacts for ([raised in this proposal's public
   discussion](https://github.com/EpicGames/lore/pull/74#issuecomment-4907103547)) and commit onto the branch's latest
   without first syncing to it, the workflow Perforce supports by letting a submit land on the newest revision, its
   *head*, while the rest of the workspace stays at the revisions it was synced to. A Lore developer who wants to commit
   one stream, keep it in the working tree and go on building the next one on top of it, without taking in everyone
   else's changes after each commit, can't.

The result is that developers either serialize naturally parallel work, pay the overhead of extra branches and instances
to run it in parallel, or let everything pile into one tree and disentangle it by hand — re-deriving boundaries that
were obvious while the code was written and are easy to get wrong afterward.

Conflicts add a second kind of friction, orthogonal to keeping streams apart. When in-progress work does collide — with
an incoming sync, a branch switch, or another stream touching the same lines — resolution today is a blocking,
all-or-nothing modal: the developer must resolve or abort *right now*, before anything else can proceed. There's no way
to set a conflict aside and keep working a different stream, to defer a low-priority clash until later, to back up a
half-finished resolution, or to pick one up on another machine — and a single unresolved conflict freezes the whole
tree. The more often the branch moves under in-progress work, the more this all-or-nothing model bites.

The need to keep work durable is sharpest in an editor that saves continuously: every save should be kept, so that
nothing is ever lost, without its user choosing what to commit or when. Lore commits only when asked, so such an editor
has to commit each save itself, onto a branch it keeps for the purpose. That branch keeps the work durable while leaving
every other need above unmet: the user can't see it as several streams, organize in-progress work into separate units,
park one while keeping others live, or move a unit onto a different branch. Lore has a `personal` branch category, which
keeps a branch from being another branch's parent ([`lore-revision/src/branch.rs`](../../lore-revision/src/branch.rs)),
but nothing that organizes, parks or moves the work on such a branch.

This matters more as Lore moves into large monorepos, where an instance per stream is a full working tree unless the
file system can clone one ([`2026-10-31-copy-on-write-instance-clone`](2026-10-31-copy-on-write-instance-clone.md)), and
even a cloned one keeps its stream in a tree of its own, and as automated tooling and agents produce changes a human
must later sort and attribute. The recent move to make per-file modification state a first-class, persistently tracked
concept ([`2026-05-03-modified-file-tracking`](2026-05-03-modified-file-tracking.md)) closed one part of this gap; the
remaining need is to let a single instance carry **several ongoing streams of work in one tree** — separable down to the
hunk, parkable without disturbing the others, movable between branches, committable one at a time onto a busy branch
while the developer keeps building on what they committed, and safe from loss as work happens and reachable from the
developer's other machines.

## Goals / Non-Goals

### Goals

1. **Carry several streams of work co-resident in one instance and one working tree.** A developer should keep multiple
   in-progress streams live at the same time without a second instance and without switching branches. *(Motivation 1,
   5.)*

2. **Separate streams down to the hunk, not just the file.** Two changes in the same file should be assignable to
   different streams. *(Motivation 1.)*

3. **Park and bring back a stream without disturbing the others.** A developer should remove one stream's changes from
   the working tree and bring them back later, with the other streams untouched and without committing the parked stream
   onto a branch prematurely. *(Motivation 2.)*

4. **Commit a stream's work continuously and durably, on every machine.** Lore should commit in-progress work onto its
   stream automatically as work happens, without an editor or tool having to commit it, producing durable history that
   survives a lost working tree; when the stream is pushed, that history is also an off-machine backup the developer can
   pick up on another of their machines. *(Motivation 4.)*

5. **Treat a stream as a movable unit.** A developer should move a whole stream onto a chosen existing branch or a new
   one — by switching to it and committing — without re-applying its changes by hand. *(Motivation 3.)*

6. **Make managing many streams cheap.** Listing, attaching, detaching, and reassigning changes between streams should
   be low-overhead operations a developer runs routinely. *(Motivation 5.)*

7. **Toggle changes on and off.** A developer should switch a set of changes in and out of the working tree at will — to
   test combinations of in-progress work, isolate a problem, or keep long-lived debug and utility changes that never
   ship. *(Motivation 6.)*

8. **Defer and resolve conflicts in an orderly fashion.** When work conflicts, a developer should be able to set the
   conflict aside as committed, recoverable state and resolve it later — incrementally, without it freezing other work
   or being lost — instead of resolving or aborting on the spot. A pending merge, cherry-pick or revert still holds up
   syncing and switching until it's committed or aborted, as it does today. *(Motivation: conflict friction.)*

9. **Commit and keep building on the committed work, without syncing.** On a busy branch, a developer should commit a
   changeset, land it on the branch's latest and go on working on top of it — the next changeset, or a fix to what they
   just committed — while the instance stays on the revision it's on, with the committed changes kept in the working
   tree and tracked as committed rather than as work in progress until the developer syncs, and with the instance's
   branch never holding a revision the remote's history doesn't. Syncing to the latest is the developer's choice, never
   a precondition for committing or for landing what they committed. *(Motivation 7.)*

### Non-Goals

- **Replacing regular branches or the remote review flow.** Changesets are a working-state mechanism that feeds the
  existing branch, commit, push and change-request workflow, not a substitute for it.

- **Branching off a changeset.** A changeset is a single linear stream that reduces to one net change; nothing is ever
  created from it, and it never forks into other branches.

- **Stacking changesets.** Changesets are peers on the ground, never built on one another, so a series of dependent
  change requests isn't a changeset workflow in this proposal: stacked work stays on branches, and changesets only move
  changes between them. The design leaves room for a later proposal to add stacking: a changeset's revisions record
  their ground (see *Ground and branch point*), and that ground could be a revision of another changeset. Order, and
  conflicts between changesets, would then exist only within a stack, which is also how a developer could try someone
  else's change that overlaps one of their own: by stacking a copy on top of their changeset.

- **Merging to or from a changeset.** A changeset reaches a regular branch only by committing and pushing it (landing
  its single net change); it's never a merge source or target. A changeset can hold the pending result of merging a
  branch into the current one, but the merge is of the branch's revision, and the changeset only holds its result (see
  *Merging, cherry-picking and reverting*).

- **Co-editing a changeset.** A changeset has a single writer, its creator. A different user can't write to it — at most
  they copy its net change into a changeset of their own, on their own ground, a side benefit rather than collaboration.
  Genuine collaboration comes from committing and pushing the changeset onto a new branch (or an existing branch) that
  others develop on, never from co-writing the changeset itself.

- **Automatic semantic merging of overlapping streams.** Attached streams must be cleanly mergeable, so their
  composition is a deterministic overlay, independent of attach order except where ground advancement makes two of them
  clash (see *Ground advancement*); the proposal doesn't automatically merge *conflicting* overlaps — the developer
  resolves a clash between two attached streams by reassigning or detaching a change, or as a conflict where ground
  advancement or a merge, cherry-pick or revert causes it, never by an automatic semantic merge.

- **A new content or diff format.** Changesets reuse Lore revisions and the existing Merkle tree; they don't introduce a
  separate patch representation.

## Proposed Design

This proposal introduces the **changeset**: a set of changes, kept as its own line of history and applied on top of the
branch the instance is on. Where a regular branch *represents a line of history*, a changeset *represents a single set
of changes to apply*. A changeset isn't a branch: it's a concept of its own, built on the machinery Lore uses for
branches — revisions, a latest pointer moved by compare-and-swap, and pushing and fetching revisions — and understood
and manipulated as one net change. No branch operation applies to a changeset and no branch listing shows one; a
changeset has only the operations this proposal defines.

**Terms.** This proposal uses the terms the [glossary](../glossary.md) defines in the sense it defines them, and adds
the following. A **changeset**'s revisions are the revisions committed onto it, its history is their sequence, its
latest is the most recent of them, and its **branch point** is the revision it was created from, as a branch's is. The
**default changeset** is the instance's changeset for new work: a change to a file no attached changeset holds goes
there, unless the caller overrides the default for its own changes (see *Choosing where new work goes*). Every instance
has exactly one, and from v2 the developer can make another attached changeset the default. The **ground** is what an
instance's changesets apply on top of (see *Ground and branch point*), a **committed changeset** is one the developer
has committed, which the ground holds until the next sync, and the instance's **push queue** is its committed changesets
that haven't landed yet, first in, first out, in the order they were committed (see *Committing a changeset* and
*Committing without syncing*). A changeset's **net change** is the difference between its latest and the ground its
latest records, which is the instance's ground while the changeset is attached (see *Ground and branch point*).
**Attaching** a changeset applies its net change to the working tree, **detaching** it removes that change, and
**re-grounding** it brings it current with a new ground. Two changesets **clash** when Lore's three-way merge of their
changes over the ground conflicts (see *Core invariant*). **Copying** a pushed changeset merges its net change into a
changeset on the copying instance, and **refreshing** a copy replaces its net change with its source's current one (see
*Copying a changeset*). A file is a **member** of a changeset when the changeset holds a change to it, and an
**intent-only** member is one whose content Lore commits only when the changeset is committed. An **unmergeable** file
is one the repository defines as unmergeable, the set the glossary calls [unmergeable
files](../glossary.md#unmergeable-file), whose edits [locks](../glossary.md#lock-n) coordinate
([Unmergeability](2026-06-19-successor-locks-unmergeable-files.md#unmergeability)), or one whose content Lore can't
merge as text (`infer_is_diffable_by_slice` in [`lore-revision/src/infer.rs`](../../lore-revision/src/infer.rs)), such
as a binary asset. *Committing onto a changeset* creates a revision of the changeset from its members' content;
*committing a changeset* finalizes it, committing its last revision onto it and putting it in the push queue, and
pushing then lands it, creating a revision of the branch from its net change. Both are `commit` in the glossary's sense,
a verb whose result is a revision, and only a landing creates a revision of a branch. A **pushed** changeset is one
whose revisions Lore pushes to the remote, and a **local-only** changeset one whose revisions stay on the instance. The
**commit delay** is how long Lore waits after the last file marked dirty on a changeset before it commits onto the
changeset. A change **lands** on a branch when a revision holding it becomes the branch's latest; *landing* a committed
changeset is the three-way merge onto the remote latest that pushing runs, as *Committing without syncing* describes.
Marking a file dirty, staging, resetting, syncing and pushing keep their meanings, extended to changesets as the
sections below describe; *Compatibility* lists the glossary entries this proposal changes.

**Core invariant.** This is essentially set theory. Within the current view, the working tree is *exactly* the ground
(below) plus the sum of the attached changesets — `working tree = ground + Σ(attached changesets)`, with no slack on
either side. Attaching adds a changeset to that sum and detaching removes it; every change in the working tree belongs
to an attached changeset — the one that already holds the affected region, or else the default or the caller's override,
while a change two attached changesets hold identically, such as a fix copied into both, belongs to both and counts once
— so the invariant holds continuously. Two refinements keep the equality exact rather than break it. A file marked dirty
since its changeset's latest, and an intent-only member, count as part of the changeset already: Lore reads their
content from the working tree when it next commits (see *Marking files dirty and committing onto a changeset*). And in a
sparse working tree both sides are read through the view filter — `ground` means the view-filtered ground and each
changeset contributes only its in-view content, so out-of-view content sits outside the equation until the view expands
(see *View filter*). Because attached changesets must be cleanly mergeable (no two touch the same region of a file), the
sum is well-defined and independent of attach order, except where ground advancement makes two of them clash (see
*Ground advancement*); a clash with a merge, cherry-pick or revert is carried too, as the conflicted state of the
changeset it clashes with (see *Merging, cherry-picking and reverting*). Two changesets touch the same region when
Lore's three-way merge of their changes over the ground conflicts, so changes on adjacent lines count wherever that
merge counts them as a conflict, and a change to the merge applies to branches and changesets alike. Every operation
below maintains this invariant, and an interrupted one re-establishes it when it's run again (see *Interrupted
operations*).

**Ground and branch point.** The **ground** is the revision the instance is on, on its current regular branch — "where
you are" in the revision graph; it's per-instance and may differ from one of the creator's machines to the next. When
the developer has committed changesets since the instance last synced, the ground also holds them, as *committed
changesets*, until the next sync (see *Committing without syncing*); the ground is then the branch revision it's on plus
its committed changesets, kept as one revision, so every two-way diff below is still against a single tree. A [selective
sync](../glossary.md#selective-sync) composes the ground the same way, from the old ground and the files it synced (see
*Ground advancement*). A changeset's history starts at the revision it was created from, its branch point, which is only
its origin: Lore always keeps a changeset's latest current with the ground — attaching and ground advancement merge the
ground in (below) — so the changeset's net change is the **two-way diff between the current ground and its latest**, and
the branch point plays no part in computing or committing it. (When the changeset conflicts with the ground, its latest
holds the conflict; its net change is then the file's last content without a conflict, and the conflict is only what the
working tree shows — see *Conflicts are first-class*.) Each revision of a changeset records the ground it was committed
against, as a revision hash in its revision metadata, the way `cherry-picked-from` names a revision today
([`lore-revision/src/metadata.rs`](../../lore-revision/src/metadata.rs)). The recorded ground is the base revision of
every merge that brings the changeset current — attaching it, ground advancement and copying it — and the net change of
a detached changeset, or of a pushed one read on another machine, is the two-way diff between its latest and the ground
that latest records, since the reader's own ground can differ. What travels between machines is therefore the
changeset's history together with the grounds it records: pushing a revision of a changeset also pushes its recorded
ground when the remote lacks it. A branch revision the instance synced to is on the remote already, while a ground that
holds committed changesets is a revision of the instance's own, which the remote never has. (*Goal 1.*)

Visually, it's an ordinary multi-branch revision graph. The instance is on one revision of its current branch, its
ground; the changesets apply on top of that ground (the figure shows the v2 picture, with two changesets attached at
once):

```text
   main   ●────●────●────●   r4   ◄── ground: current revision (r4) on the current branch (main)
          r1   r2   r3   r4
                │    │
                │    └─▶──●──●──●  feature/login (another branch — branch point r3, not current)
                └─▶──●──●          release/1.0   (another branch — branch point r2, not current)

   the ATTACHED changesets apply on top of the ground (main @ r4) in the working tree:

          r4 ──┬──▶  ui-tweak     ●──●──●   (≡ one net change)
               └──▶  debug-logs   ●         (≡ one net change)

   DETACHED — kept, but parked off-disk (not in the working tree); each one is
   materialized onto the ground at the moment it's attached:

          bugfix        ●──●          (≡ one net change)
          experiment    ●──●──●──●    (≡ one net change)

   legend:  ●  a revision        ●──●──●  a changeset's history
            ≡  the whole changeset squashed to one net change; `commit` writes it
               as one new revision on the current branch
```

**The default changeset.** Every instance always has exactly one default changeset, always attached, and any change to a
file no other attached changeset holds belongs there unless the caller overrides it (see *Choosing where new work
goes*), so by default *all* local work already belongs to a changeset. Lore creates the default changeset for a new
instance, and creates a fresh one to take the default role, holding what the commit leaves behind, whenever the default
changeset is committed (see *Committing a changeset*). Each changeset it creates this way is the instance's own,
attached on no other instance, and takes the instance's setting for pushing changesets, or the repository's when the
instance has none (see *Local-only or pushed*), except the one an upgrade creates for an existing instance, which starts
local-only (see *Migration Plan*). The developer opts into organization by moving files (and, from v2, hunks) out of the
default into separate changesets — not by opting in to tracking at all — and from v2 can make another attached changeset
the default. The default changeset can't be detached or discarded while it's the default, so the developer makes another
changeset the default first; resetting its changes clears it, and it persists as the empty catch-all. The one exception
is committing it: it then leaves the attached set like any committed changeset, and the fresh changeset takes the role.
The changeset Lore created for an instance that's gone, such as a lost machine's or a deleted instance's, can be
discarded like any other. (*Goals 1, 2, 6.*)

**Names.** A changeset's identity is a 16-byte ID, as a [branch ID](../glossary.md#branch-id) is, and it has a name for
people to identify it by, beside an optional `description` in its metadata that says what it contains. A name is a
label, not an identity: two changesets can share one. A command accepts a name where it picks out exactly one changeset,
looking among the caller's changesets on the instance first, then among their pushed ones, and among another user's when
the command names that user; Lore refuses an ambiguous name and lists the candidates with their ID, creator, instance
and when Lore last committed onto them. Since a name maps to nothing, there's no name-to-ID mapping to keep consistent,
and machines that name changesets alike while offline can't conflict. Lore names every default changeset it creates
`default`. (*Goal 6.*)

**Presentation.** Lore presents changesets separately from regular branches: they don't appear in `lore branch list`. A
dedicated `lore changeset` listing shows them by name and ID, each marked *attached* or *detached*. Keeping the two
kinds in distinct views avoids blurring the regular-branch concept — a regular branch is mutually exclusive in the
working tree, a changeset additive. (*Goal 6.*)

**This folds marking files dirty and staging into the changeset.** Today Lore keeps an instance's local changes in its
staged anchor: dirty and staged flags on a tree of the paths that differ from its revision, with each file's content
read from the working tree when committing ([system design,
§15](../explanation/system-design.md#15-state-detection-and-staging)). This proposal moves both into the changeset. A
file marked dirty — by an editor or file-system watcher, or by the `lore dirty` call those tools use — becomes a member
of a changeset, and Lore commits its content onto the changeset (see *Marking files dirty and committing onto a
changeset*). A file's modification state becomes its membership in a changeset, replacing the per-file *dirty* flag from
[`2026-05-03-modified-file-tracking`](2026-05-03-modified-file-tracking.md). `lore stage` remains as the way to choose
which members to include when committing the changeset, with no staged state of its own beside the changeset. Membership
is file-granular in v1 and hunk-granular from v2. `lore status` reports each attached changeset and the changes it
holds, and `lore commit` commits a changeset, which `lore push` then lands on the current branch — the whole changeset
by default, or only the staged files when some are staged (see *Committing a changeset*). This proposal supersedes that
LEP, keeping its `--scan` reconciliation (see *Scanning*) while replacing the per-file dirty flag. (*Motivation 4.*)

**The single-changeset case is today's behavior, give or take one default.** With only the default changeset — the
configuration a developer who never splits work into streams stays in — the model is the familiar dirty, stage and
commit loop. The default changeset's members are the files marked dirty; `lore stage` marks which of them to commit, as
today; `lore status` shows what it shows today; and committing the staged files commits them and carries the rest
forward in a fresh default changeset, which to the developer is the same as committing staged changes today. Two
differences are deliberate. Committing with **nothing** staged commits the *whole* changeset, where `lore commit` fails
today because nothing is staged (`NothingStaged` in [`lore-revision/src/commit.rs`](../../lore-revision/src/commit.rs)),
so `lore commit` ships all in-progress work. And `lore sync` no longer refuses while files are staged, as it does today
unless `--force` or `--reset` discards the staged state
([`lore-revision/src/revision/sync.rs`](../../lore-revision/src/revision/sync.rs)): a sync re-grounds the staged files
with the rest of the changeset, and they stay staged. It still refuses while a merge, cherry-pick or revert is pending
(see *Merging, cherry-picking and reverting*). Underneath, committing and pushing change too: committing puts the
changeset in the push queue instead of writing a revision on the branch's local latest, and pushing lands it, so the
loop of committing and pushing stays, but a committed change reaches `lore history` once it has landed, and a sync waits
until everything committed has (see *Committing without syncing*). Changesets are a strict superset: the single-stream
workflow is unchanged until the developer creates a second changeset — yet the unification is already in place
underneath. One thing *is* new even here: Lore commits the default changeset's work onto it automatically, so all
in-progress work gains a local history, and in a repository that pushes changesets it's backed up to the remote too —
invisible to the dirty, stage and commit loop, but there a real change in posture (see *Privacy Considerations*).

**Scanning.** A scan reconciles the file system against the attached changesets: it marks each changed file dirty on the
changeset that already holds it, or, for a file no attached changeset holds, on the default changeset or the caller's
override. Where a file belongs to more than one attached changeset, attribution follows the same rule as edits (see
*Edit attribution*).

**Marking files dirty and committing onto a changeset.** These are separate steps. `lore dirty` marks a file changed, as
today: it reads no content and commits nothing, so an editor or watcher that reports every save costs no more than it
does now, and the mark stays local and is never pushed. A file marked dirty becomes a member of the changeset that
already holds it, or else of the default changeset or the changeset the caller overrides it with (see *Choosing where
new work goes*). Lore then commits the content of a changeset's members onto the changeset as one new revision of it,
reading each file from the working tree as committing does today, in three cases:

- **Automatically, after a delay.** Once the *commit delay* has passed since the last file was marked dirty on a
  changeset, Lore commits onto it; each new mark starts the delay again, so a burst of saves becomes one revision. The
  Lore process that received the marks commits them when the delay passes: the service process, or the Lore library
  inside the editor that marks the files. An editor therefore commits nothing itself: Lore commits each burst of its
  saves. Without a long-running Lore process, the next Lore command that takes the repository's write token after the
  delay commits them. A commit delay of zero turns automatic committing off. The commit delay is a repository setting
  that an instance can override, so a build machine's instance can turn automatic committing off for itself. In the
  first implementation the commit delay is one setting for every file. A later extension can choose it by file type, so
  that Lore commits text such as source code as soon as it's marked dirty, without making the mark wait, while large
  binary content waits for the delay.
- **On request.** `lore changeset commit` commits onto a changeset at once, with an optional message describing the
  revision, so an editor or build tool can commit at moments it knows matter, such as after a successful build, and a
  developer can name a state to return to.
- **Before an operation that rewrites the working tree.** Syncing, switching, detaching, resetting, and committing a
  changeset first commit onto each attached changeset the files marked dirty since its latest, so no change Lore was
  told about is lost.

Lore commits onto a changeset even while it has a conflict: it commits the conflicted content like any other (see
*Conflicts are first-class*), so a half-finished resolution is backed up too. Pushing a changeset's new revisions never
holds up committing them, or any other Lore operation: Lore pushes them afterward, and a revision stays local until its
push succeeds (see *Local-only or pushed*). `lore status` reports that pending work for each changeset: the files marked
dirty but not yet committed onto it, and when the commit delay will commit them; the revisions not yet pushed; and the
last push that failed, if any. It reads only local state, so it stays cheap to call. The process doing the work also
emits an event as it happens — the service process to the commands and tools it serves, and the Lore library to the
editor it runs in — each time it commits onto a changeset and each time a push succeeds or fails, so an editor can show
what's backed up without polling. These events stay on the machine, and the remote publishes no
[notification](../glossary.md#notification) for a changeset push, only for a branch push as today, landings included, so
automatic committing floods no subscriber and an older one sees nothing new. (*Goals 4, 6.*)

**Intent-only members and large files.** An intent-only member is one whose content Lore leaves out of the revisions it
commits onto the changeset, and reads from the working tree only when the changeset is committed — the way staging
treats every file today. A developer or tool can make a member intent-only when marking it dirty. A repository can also
opt in to a size threshold, kept in its repository metadata, above which Lore makes a member intent-only automatically:
there's none by default, so every member's content is committed onto its changeset, and pushed with it where the
changeset is pushed, and an administrator sets one to control how much data in-progress work sends to the server.
Because an intent-only member's content is never in a revision of the changeset, Lore never pushes it. Lore neither
hashes nor stores that content before the changeset is committed, so no revision of the changeset refers to content the
remote lacks — the server refuses a pushed revision that does (`verify_incoming_fragments` in
[`lore-server/src/grpc/handlers/branch_push.rs`](../../lore-server/src/grpc/handlers/branch_push.rs)). An intent-only
member's membership stays on the instance too: another machine sees the changeset without the file, and committing the
changeset from there commits it without the file. The trade-off is that an intent-only member has no backup until the
changeset is committed and pushed, and only the instance that marked it can commit it. (*Goals 4, 6.*)

**A line of history, handled as a unit.** A changeset is a real sequence of revisions, not a single stored diff. Work
accumulates as successive revisions of it, so the changeset carries its own durable, inspectable history. The developer
never manages those revisions individually: attaching, detaching and committing a changeset all act on it as a whole —
on its net change against the current ground. This is the StGit idea of a stack of patches handled as one series,
applied to a line of Lore revisions. (*Goals 4, 5.*)

**Linear and non-branchable.** A changeset is strictly linear: it has no internal branching, and nothing — neither a
regular branch nor another changeset — can be created from it. Its revisions exist only to keep the changeset's
progress; what a changeset *means* is its single net change against the current ground, and that's what committing it
ultimately delivers. Every changeset applies directly on top of the ground rather than on another changeset, so they're
peers, not a stack; attaching reconciles each against those already attached (see *Attaching brings the changeset onto
the ground*). (*Goals 3, 5.*)

**Attach and detach.** Attaching materializes a changeset's net change in the working tree; detaching removes it,
leaving each file as the ground and the remaining attached changesets define it. Several changesets may be attached at
once (in v2), their changes overlaid in the one tree. Detaching parks a changeset off-disk without committing it or
evicting the others: it first commits onto the changeset the files marked dirty since its latest, so no change is lost,
then removes the changeset from the attached set and its contribution from the working tree, so the core invariant holds
once it completes (see *Interrupted operations*). Detaching also releases the locks on the unmergeable files the
changeset edits, and attaching takes them again (see *Locks*). Because a conflict is ordinary changeset content, a
changeset can always be detached — even mid-conflict, parking with its conflict intact for a later attach. A changeset
stays attached until the developer detaches it, commits it or discards it, so changes that never ship can be switched in
and out for as long as the developer wants. (*Goals 1, 3, 7.*)

**Attaching brings the changeset onto the ground.** Attaching brings the changeset current with the ground — a three-way
merge of the changeset's latest with the ground, taking the ground its latest records as the base revision — and applies
the result to the working tree, on top of any already-attached changesets. When the ground has moved under the
changeset, Lore commits that merge — clean, or conflicted as *Conflicts are first-class* describes — onto the changeset
as a new revision whose parent is its latest, so the latest holds the file's full current content and matches the
working tree. Composition with the *other* attached changesets is different: each attached changeset keeps only its own
changes over the ground (it never absorbs another changeset's), and the working tree overlays them. Two attached
changesets that touch the same file therefore **must be cleanly mergeable** — a hard requirement that keeps the
composition order-independent, except for a clash that ground advancement causes (see *Determinism*). If a changeset's
changes conflict with the ground, the attach still **completes**: Lore applies the conflicted result, with conflict
markers, to the working tree and commits it onto the changeset as a revision flagged *conflicted*, to be resolved later
(see *Conflicts are first-class*). A conflict with an *already-attached* changeset is different — the clean-mergeability
requirement forbids it, so the developer reassigns or detaches the clashing change rather than overlaying a conflict.
Attaching only ever adds revisions to the changeset's history — it never rewrites earlier ones, and never folds one
attached changeset's changes into another. Because attached changesets conflict with *each other* only as one
changeset's conflicted state (a ground conflict is the changeset's own marked region, and so is a clash that ground
advancement or a merge, cherry-pick or revert causes), the attached set always composes consistently in the working
tree. (*Goals 1, 3, 5.*)

**Ground advancement.** When the ground advances — a sync or switch, or committing a changeset — Lore brings each
attached changeset current with the new ground, reusing the attach merge, and commits the merged result onto the
changeset, so its latest follows the new ground and its net change stays the two-way diff against it. A changeset that
already conflicts doesn't re-merge its conflict — Lore discards the conflicted content, with the merge copies it names,
and re-merges the file's last content without a conflict against the new ground (yielding a fresh conflict with fresh
merge copies, or none), so conflicts never compound across grounds (see *Conflicts are first-class*). The new ground can
also make two attached changesets clash with each other though neither changed, for instance by changing the unchanged
line that separated their changes. The sync or switch still completes: Lore merges the more recently attached of the two
onto the new ground with the other's change applied, and the clash becomes that changeset's conflicted state, so the
other stays clean and the working tree still composes. This is the one place attach order matters, and only for the
files that clash. The developer resolves it like any conflict, for instance by moving the clashing change into one of
the two changesets. Until then, Lore refuses to commit the conflicted changeset, as for any conflict; committing the
other one puts its change in the ground, which turns the clash into an ordinary conflict with the ground, and detaching
the other one merges the conflicted changeset again onto the ground alone. Detached changesets stay unchanged until
they're next attached, which brings them current. A sync or switch also drops the ground's committed changesets, and
Lore refuses one while the push queue holds a changeset that hasn't landed (see *Committing without syncing*). A
selective sync (`lore sync --root-file`) advances the ground for the files it syncs only: the ground becomes the old
ground with those files taken from the target revision, a revision of its own like a ground that holds committed
changesets, and the attached changesets re-ground onto it as on any sync. The working tree is then still exactly the
ground plus the attached changesets, so files it didn't sync don't look changed and the files it synced aren't taken for
the developer's own changes. Each revision of a changeset records, beside its ground, which revisions that ground's
files came from — its branch revision, the revision each selective sync since took its files from, and its committed
changesets — so `lore status`, the changeset's history and another machine copying it can tell which files were at which
revision. A later sync of the whole tree makes the ground a branch revision again. (*Goals 1, 3, 9.*)

**Conflicts are first-class.** A conflict between a changeset and the ground is ordinary state, not a modal to clear
before anything else can happen. Lore commits the conflicted content onto the changeset as a revision flagged
*conflicted*, reusing Lore's existing conflict flags and [file metadata](../glossary.md#metadata) — no new format. Every
conflict comes with the file's three [merge copies](../glossary.md#merge-copy), as a merge writes them today, but they
never enter the changeset's tree: the conflicted file's metadata names their content, and Lore writes them beside the
file wherever it materializes the conflict, as described below. A mergeable file's conflict is the file with its
conflict markers. So a conflicted changeset can take further revisions, be detached and parked, and reach the creator's
other machines, then be resolved later — incrementally, file by file, each step of the resolution its own revision with
full history. Because the conflict comes from the ground, not from the changeset's own content, re-grounding stays
clean: Lore takes the file's last content without a conflict — the changeset's own version — and re-merges that against
the new ground, discarding the prior conflict and its merge copies rather than re-merging them, so nothing compounds
across grounds or machines. The one caveat: resolution in progress isn't carried across a re-ground — it stays in the
changeset's history, recoverable, and a later, smarter rule could re-ground from it instead of the last content without
a conflict, with no format change. An unmergeable file has no conflict markers, so Lore keeps the changeset's version at
the file's path, since it's the developer's work, and flags it *conflicted*. For either kind of file, the metadata names
the content of the changeset's version, the ground's and the base revision's, and whenever Lore materializes the
conflicted file — as the conflict arises, and each time the changeset is attached, on this machine or another — it
writes them beside the file as `<file>~mine`, `<file>~theirs` and `<file>~base`, the names a merge gives them today
(`MINE_SUFFIX`, `THEIRS_SUFFIX` and `BASE_SUFFIX` in
[`lore-revision/src/repository.rs`](../../lore-revision/src/repository.rs)). Every repository's ignore filter keeps them
out of scans and staging, as it keeps a merge's out today (`from_instances` in
[`lore-revision/src/filter.rs`](../../lore-revision/src/filter.rs)), and detaching the changeset removes them with the
rest of its contribution. So the changeset's revision holds the conflict exactly as the working tree shows it: the
working tree stays the ground plus the attached changesets, the merge copies being ignored files Lore derives from the
revision, and the conflict reaches another machine with no special handling. Carrying them costs no storage, since the
metadata only names content Lore already stores — for a conflict with the ground, in the changeset's history, the ground
and an earlier ground — and [deduplication](../glossary.md#deduplication) stores it once. Resolving keeps one side's
content, or new content, at the file's path, clears the metadata naming the merge copies and removes them, and commits
the result onto the changeset; keeping the changeset's version replaces the ground's change to the file once the
changeset lands, the lost change that locks on the files a repository defines as unmergeable exist to prevent (see
*Locks*). A conflicted revision is ordinary changeset state: the changeset can be attached and materialized in the
working tree, detached, pushed and copied with it like any other revision. The one thing a conflict blocks is committing
the conflicted files: the developer can commit the changeset once they resolve the conflict with `lore file resolve`,
which commits the resolution onto the changeset, and before that they can commit only the staged files without a
conflict (see *Committing a changeset*), so the push queue, and so a branch, never receives conflict markers or a
conflicted file's merge copies. Conflicts between changesets remain the exception: the clean-mergeability requirement
keeps two attached changesets from conflicting with each other, so the overlay stays well-defined, and the conflicts
between them that Lore carries are a clash that ground advancement causes, as the more recently attached changeset's
conflicted state (see *Ground advancement*), and a clash with a merge, cherry-pick or revert, as the conflicted state of
the changeset it clashes with (see *Merging, cherry-picking and reverting*). (*Goals 3, 4, 8.*)

**View filter.** In a sparse working tree, attaching materializes only the changeset's in-view paths; changes the
changeset holds outside the current view stay in it and are committed in full, reaching the disk only if the view later
expands to include them. Changesets thus respect the sparse model rather than silently widening it. When ground
advancement, attaching or copying finds a conflict in a file outside the view, Lore handles it as a merge on a branch
does, and any change to that handling applies to branches and changesets alike. Today a merge resolves such a file as
theirs, since there's no file in the working tree to resolve it in (`realize_file_merge` in
[`lore-revision/src/fs/realize.rs`](../../lore-revision/src/fs/realize.rs)), so the changeset's own change to that file
then remains only in its earlier revisions. (*Goal 1.*)

**Choosing where new work goes.** A change to a file an attached changeset already holds goes to that changeset (from
v2, to the changeset that holds the region it touches, as *Edit attribution* describes). A change to a file no attached
changeset holds goes to the default changeset, unless the caller overrides the default for its own changes: a caller —
an editor, a build tool, an agent process or a shell — can name a changeset on a `lore dirty` call, or once for every
call its process makes, and its new changes go there instead. The override is the caller's own and never stored in the
instance, so agents working in parallel in one instance each keep theirs, while every tool still agrees on the one
default. A file another attached changeset holds still goes to that changeset, and `lore dirty` reports that to the
caller, so a tool can warn a developer whose change went somewhere they didn't mean — one who started a fix in its own
changeset and then edited a file the feature changeset holds, say. To change where new work goes for every caller, the
developer makes another attached changeset the default. Committing automatically follows the same rule, and reassigning
changes (see *Reassigning changes*) moves work after the fact. How a process names its override, such as through an
environment variable that the CLI and the library read, is left to the implementation. In v1 the default changeset is
the only one, so every change goes there; overriding the default and changing it arrive with v2. (*Goals 1, 6.*)

**Hunk-level membership (v2).** A changeset's membership is kept at hunk granularity, so two edits in the same file can
belong to different changesets. This needs no patch format: each changeset holds the file's full content as that
changeset sees it — the ground's file with only that changeset's hunks applied — and composition is an ordinary
three-way merge against the ground, with hunk membership a presentation over that whole-file content. An unmergeable
file has no hunks: the whole file is one region, so it belongs whole to one attached changeset, and two attached
changesets that both change it always clash. Lore refuses to attach a changeset that changes an unmergeable file another
attached changeset holds, as for any clash between attached changesets, and the developer settles it by detaching one of
them, moving the file's change from one to the other, or resetting it in one. This is a v2 capability; v1 tracks
membership per whole file. *Edit attribution* describes which changeset an edit goes to. (*Goal 2.*)

**Reassigning changes.** A developer or tool can move or copy a file's changes — or, from v2, an individual hunk's —
from one changeset to another. This is how a developer organizes work into changesets after the fact: pull a stray edit
out of the default changeset into the changeset it belongs to, or copy a shared fix into a second changeset that also
needs it. An unmergeable file's change moves whole, never by hunk, and Lore refuses to copy it into another attached
changeset, where the two changes would clash. (*Goals 2, 6.*)

**Resetting vs unstaging.** These are different operations. `lore unstage` deselects a staged file — the change stays in
the changeset, only left out when the changeset is next committed (the inverse of `lore stage`). To *drop* a change
outright, a developer resets the file in the changeset (`lore reset`); because the changeset keeps its history, the
change can come back later by resetting the file to an earlier revision of the changeset. Dropping a change is another
revision of the changeset, not a separate staging state. (*Goals 4, 6.*)

**Committing a changeset.** Re-grounding a changeset onto a different revision or branch needs no dedicated operation:
syncing or switching re-grounds every attached changeset (see *Ground advancement*), so moving a changeset's work onto a
branch takes only committing and pushing it. Committing a changeset finalizes it: Lore commits onto it the files marked
dirty since its latest, takes its net change as it stands, with the developer's message, and moves it out of the
attached changesets into the ground, as a **committed changeset** at the back of the instance's **push queue**.
Committing writes no branch revision and doesn't move the branch's local latest, and it leaves the working tree as it
is. Pushing then **lands** each committed changeset on the branch: the server squashes it into its single net change and
writes that as one new revision on the remote latest (see *Committing without syncing*). `lore commit` commits the
default changeset, and from v2 the developer names another changeset to commit that one instead. Neither committing nor
landing is a cross-branch merge, and neither requires a sync first. Lore refuses to commit a changeset with a conflict,
so the push queue, and so a branch, never receives conflict markers or merge copies: the developer resolves the
conflict, which commits the resolution onto the changeset, and then commits the changeset — or stages only the files
without a conflict and commits those, leaving the conflicted files in the changeset, still conflicted. In v1, where the
default changeset holds all of a developer's work, this keeps one conflicted file from blocking every other change. By
default committing takes the changeset's *whole* net change; if some files are staged (`lore stage`), it takes only
those. Either way the committed changeset is the changeset itself, with its ID, its history and the message, and
whatever it leaves behind continues in a **fresh changeset** on the new ground. The fresh changeset takes over the
original's name, its description, its attachment and, for the default changeset, the default role, and takes the setting
for pushing as any changeset Lore creates does (see *Local-only or pushed*). Its first revision names, in its revision
metadata, the changeset it continues, so a copy's `lore status` follows the work there rather than reporting its source
committed (see *Copying a changeset*). After a whole commit the fresh changeset starts empty. A changeset's history
therefore reaches back only to the last time it was committed, and the default changeset's never grows for the
instance's whole life. This is the classic way of committing staged changes, followed by carrying the rest forward. To
commit a changeset onto a *different* branch, the developer switches to that branch first — switching re-grounds every
attached changeset onto it; any conflict against it becomes the changeset's own marked state, resolved before committing
there. There's no committing onto an arbitrary target. A changeset is never a merge source or target: it reaches a
regular branch only by committing and landing it, never by merging. Together these let a developer move a changeset
between branches and decide where and when it ships, treating the whole changeset as one unit. (*Goals 3, 5.*)

**Merging, cherry-picking and reverting.** Merging a branch into the current one, cherry-picking a revision and
reverting one keep their commands, and their pending result lives in a changeset rather than the staged anchor. In v1 it
lives in the default changeset, mirroring today: the result becomes staged members beside the developer's own unstaged
work, as a merge's result and files marked dirty sit together today, a conflict takes the forms *Conflicts are
first-class* describes, with the side the operation brings in as `~theirs`, and the default changeset records the
revision being merged, cherry-picked or reverted. Committing the default changeset then puts it in the push queue to
land as the merge revision, with that revision as its second parent, or as a revision with the cherry-pick or revert
metadata, and Lore commits a pending operation only whole, once its conflicts are resolved. As today, Lore refuses to
start one while files are staged ([`lore-revision/src/branch/merge.rs`](../../lore-revision/src/branch/merge.rs)), and
aborting resets the changes it brought and leaves the developer's own work. From v2, each runs in a changeset of its own
instead: Lore creates it from the ground, attached, holding the result and its conflicts, so the developer's other
changesets stay unchanged; committing it queues the merge revision, and discarding it aborts the operation. Where an
attached changeset's change to a file conflicts with the operation's change, that changeset carries the conflict as its
own conflicted state, committed onto it, as with a clash that ground advancement causes, while the operation's changeset
holds the whole result, so the revision it lands is complete. Once that revision is committed, its change is in the
ground, and the other changeset's conflict becomes an ordinary conflict with the ground. In both phases, Lore refuses a
sync or switch while an operation is pending, as it does today, since the pending result is staged state
([`lore-revision/src/revision/sync.rs`](../../lore-revision/src/revision/sync.rs), and `branch_switch` in
[`lore-revision/src/repository.rs`](../../lore-revision/src/repository.rs)). (*Goals 1, 8.*)

**Committing without syncing.** On a busy branch, the latest moves past the ground between any two of a developer's
commits, so neither committing nor pushing waits for a sync, and neither moves the instance. Committing puts the
changeset in the push queue, in the ground (see *Committing a changeset*), and the ground is then the branch revision
the instance is on plus its committed changesets, kept as one revision of its own that's never the latest of any branch.
The working tree keeps the committed change exactly as the developer made it, which is the state they built and tested.
Later edits to its files are changes against it, like edits to any ground content, so fixing a line just committed is an
ordinary change in the default changeset, and committing that fix queues it behind the first. A developer therefore
commits one changeset after another, each building on the ones committed before it, and syncs only when they choose to.
The figure follows one developer's work from the working tree to the remote while other developers push onto the same
branch:

```text
   WORKING TREE ── on disk, or a virtual instance: editors, tools and builds write files here
        │
        │  `lore dirty` from the editor or tool, or the virtual instance detecting the write: the file becomes a
        │  member of the changeset that holds it, or of the default changeset
        ▼
   ATTACHED CHANGESETS ── the work in progress, on top of the ground
        default   ●──●──●   members a.cpp, b.h, with a.cpp staged     ● Lore commits onto a changeset once the
        feature   ●──●      members ui.cpp                              commit delay has passed since the last mark
        │
        │  `lore commit`: the staged files, or the whole changeset, become a committed changeset at the back of the
        │  push queue; the rest continues in a fresh changeset; no branch revision, and the local latest stays put
        ▼
   GROUND ── what the instance is on: its branch revision plus its committed changesets
        r100 ──▶ C1 ──▶ C2 ──▶ C3 ──▶ C4
                 └─landed┘     └─ push queue, first in, first out: C3 lands next
        │
        │  `lore push`: land the push queue from the front, each changeset as one revision with one parent on the
        │  remote latest; stop at a refusal, and reopen a changeset whose landing conflicts
        ▼
   REMOTE main ── other developers push all the time, while the instance stays on r100
        r100 ─ r101 ─ r102 ─ r103 ─ r104 ─ r105 ─ r106 ─ r107 ─ r108 ─▶
                                    └─ C1                └─ C2

   `lore sync`: refused while the push queue holds a changeset; after that, the ground becomes the revision synced
   to, r108 say, which holds C1 and C2, and the working tree and the build catch up in one go
```

Pushing lands the push queue on the remote latest, first in, first out. Each committed changeset lands as one new
revision whose only parent is the remote latest, holding the changeset's net change merged onto it by a three-way merge
that takes the changeset's recorded ground as its base revision, the changeset's content as one side and the latest as
the other; the push first sends the changeset's last revision and its recorded ground when the remote lacks them (see
*Ground and branch point*). When the ground is still the remote latest, the landing needs no merge. The server runs the
merge, extending its fast-forward merge, which merges the same three trees today but writes a merged revision with the
pushed revision as its second parent. That merge works on whole files today, refusing any file both sides changed
(`try_fast_forward_merge` in
[`lore-server/src/grpc/handlers/branch_push.rs`](../../lore-server/src/grpc/handlers/branch_push.rs), with `is_conflict`
in [`lore-revision/src/change.rs`](../../lore-revision/src/change.rs)). A repository can opt in to having the server
merge inside files instead, with the text merge the client runs, so edits that don't overlap land even when the branch
changed the same file; otherwise the server lands whole files, and a landing that touches a file the branch also changed
is refused. With one parent, a branch that most developers push onto without syncing stays a single line of revisions,
one for each change. Pushing a branch the remote doesn't have creates it there first, so every branch works this way. A
landing touches no file in the working tree and moves nothing on the instance: the branch's local latest stays where it
was, and the committed changeset stays in the ground, marked with the revision it landed as, which `lore status`
reports. The instance's branch therefore only ever holds revisions the remote has, and is at most behind it; the
revisions the developer's changesets landed as reach the instance with the next sync, together with everything else the
branch gained.

The push queue stops at the first landing the server refuses, so the changesets behind it wait, and the branch receives
a developer's changes in the order they were committed. A later extension can move a refused changeset out of the queue
and land the ones behind it, where Lore can prove they're independent of it. A landing refused for a conflict — the
branch changed what the changeset changed — can't go through without a resolution, so Lore **reopens** the changeset at
once: it moves the refused changeset out of the ground and back into attached work, with every committed changeset
queued behind it folded in, since each was built on it — in v1 into the default changeset, and from v2 into a changeset
of its own that keeps the refused changeset's name and message. The working tree doesn't change. The developer syncs,
which re-grounds the reopened work and carries the conflict as its own marked state (see *Conflicts are first-class*),
and commits and pushes it again once it's resolved. A landing refused for a reason that needs no change to the changeset
— a lock another developer holds on one of its unmergeable files (see *Locks*), or a permission the push lacks — keeps
the changeset committed and queued: the developer pushes again later, or reopens it on request to change it.

Committed changesets leave the ground at the next sync. A sync or switch chooses a new ground, the revision it goes to,
so it drops every committed changeset from the ground, and a selective sync does the same for the files it syncs. Lore
refuses all three while the push queue holds a changeset that hasn't landed, naming it, as it refuses a sync while a
merge, cherry-pick or revert is pending: the developer pushes first, or reopens what's queued. Dropping then loses
nothing, since every committed changeset is on the branch. A sync to the latest brings each back into the working tree
as the revision it landed as, and a sync to a revision that doesn't contain one — an earlier revision that a build
machine produced artifacts for, say — leaves it out until a later sync, as a Perforce sync to an earlier revision takes
submitted files back. Lore then discards the dropped changesets, and their revisions are reclaimed like any discarded
changeset's (see *Reclaiming discarded changesets*). (*Goal 9.*)

**Local-only or pushed.** Every changeset keeps its revisions the same way; the only difference is whether Lore
**pushes** them. Lore pushes each revision of a *pushed* changeset to the remote, so the creator's in-progress work is
backed up off-machine, and the creator can copy it onto another of their machines — to recover it after losing a
machine, or to pick up on a laptop what they started on a desktop (see *Copying a changeset*). A *local-only*
changeset's revisions stay on the instance. Whether Lore pushes is a property of the changeset, not of each time Lore
commits onto it: a changeset's history is linear, and pushing a revision sends every earlier revision the remote doesn't
have yet ([system design, §14.3](../explanation/system-design.md#143-the-push-protocol)), so a changeset can't keep some
of its revisions local while pushing later ones. Pushing therefore exposes everything committed onto the changeset
before it: making a local-only changeset pushed pushes its whole history. Anyone who can read the repository can read a
pushed changeset, since Lore restricts reading only at the [partition](../glossary.md#partition), and each repository is
one partition; a changeset adds no read restriction of its own. **Pushing is opt-in per repository.** A repository
setting, kept in its repository metadata and off by default, says whether changesets are pushed. An instance can
override it with a setting of its own, unset by default, which the developer can set either way and `lore clone` can set
to local-only, so an instance a build machine or a container clones pushes nothing. Every changeset takes the instance's
setting when it's created, or the repository's when the instance has none, each default changeset Lore creates included,
so turning the repository's setting on reaches an instance the next time its default changeset is committed. The
developer can then switch any changeset between local-only and pushed, which changes that changeset only. The one
exception is the default changeset an upgrade creates to hold an instance's existing uncommitted work: it starts
local-only whatever the setting, so upgrading publishes none of that work until its developer makes the changeset pushed
(see *Migration Plan*); the default changeset that replaces it takes the setting as any other does. Lore commits onto
every changeset automatically either way, so a local-only changeset still keeps a local history, which the reachability
collector reclaims once the changeset is discarded, or committed and dropped from the ground (see *Reclaiming discarded
changesets*). A repository that turns the setting on backs up all local work off-machine without each developer opting
in. Pushing needs a server that supports changesets: against an older server, a pushed changeset stays on the instance,
and `lore status` reports it as not backed up until the server supports them. (*Goals 1, 4.*)

**Copying a changeset.** Copying brings a pushed changeset's net change onto another instance. Lore fetches the
changeset's latest and the ground it records, and merges the net change into a changeset on the copying instance by the
three-way merge attaching uses: the recorded ground is the base revision, the pushed changeset's latest is one side, and
the receiving changeset on the instance's ground is the other. In v1 the receiving changeset is the instance's default
changeset; from v2, copying can instead create a new changeset from the instance's ground. Lore commits the result onto
the receiving changeset as one revision, and a conflict becomes that changeset's marked state, as when attaching (see
*Conflicts are first-class*). That revision names the changeset it copied and the revision of it copied, in its revision
metadata, so `lore status` can report that a copy's source has moved on since. Since the default changeset Lore creates
for an instance is attached on that instance alone, copying is how a developer recovers their work after losing a
machine — a fresh clone copies the lost instance's default changeset — and how they pick up work started on another of
their machines. Copying leaves the source as it was: once the work carries on from the copy, the developer resets the
source's changes, or discards the source when its instance is gone. Copying doesn't bring intent-only members, whose
membership stays on the instance that marked them (see *Intent-only members and large files*). In v1 a copy mixes with
the developer's own work in the default changeset, and taking it back out means resetting its files, which drops the
developer's own changes to them too; trying another user's change and dropping it again is a v2 workflow, where the copy
is a changeset of its own to detach or discard. In v2, refreshing a copy copies its source again into the same
changeset, replacing what it copied before; Lore refuses to refresh a copy that holds changes of its own beyond what it
copied, since the refresh would drop them; merging the source's new changes into them, given that the source may have
re-grounded since it was copied, is left to a later proposal. A copy that overlaps an attached changeset can't be
attached beside it, like any changeset that clashes, so trying it in v2 means detaching the overlapping changeset first
(see *Stacking changesets* for the stacked copy a later proposal could add). To find a changeset to copy, the server
lists pushed changesets by creator, with their metadata; the metadata of a changeset Lore created as an instance's
default names that instance. (*Goal 4.*)

**Cloning an instance.** A copy-on-write clone of an instance
([`2026-10-31-copy-on-write-instance-clone`](2026-10-31-copy-on-write-instance-clone.md)) copies the source's changesets
rather than sharing them. The clone gets a default changeset of its own, seeded as a copy of the source's: the same
members, intent-only ones included, the same content and the same staged files. From v2, each other changeset attached
on the source is copied the same way. Each copy records the changeset and revision it copied, as *Copying a changeset*
describes, and takes the source changeset's local-only or pushed setting; the clone also takes the source instance's own
setting for pushing, if it has one. The source's changesets stay its own, so each changeset still has one writer, and
the clone's working tree and state equal the source's, as that proposal requires. The clone needs nothing pushed, since
it reads the source's changesets locally.

**Deleting an instance.** Deleting an instance
([`2026-10-19-instance-move-and-delete`](2026-10-19-instance-move-and-delete.md)) stays as destructive as removing its
directory, and the command doesn't change. Its local-only changesets are lost with it, as its marked dirty files are
today, and in a shared store the reachability collector reclaims their revisions (see *Reclaiming discarded
changesets*). Its pushed changesets stay on the remote as backups, as a lost machine's do:
`lore changeset list --remote` shows them, naming the instance they belonged to, and the developer copies them to
recover the work or discards them.

**Virtual instances.** Changesets apply to every kind of instance, a [virtual instance](../glossary.md#virtual-instance)
included, whether [SWFS](../glossary.md#swfs) or FUSE provides its directory: what such an instance records today as
changed files and staged state becomes changeset membership, as on an [ordinary
instance](../glossary.md#ordinary-instance), whatever records it
([`2026-10-29-swfs-through-the-filesystem-provider`](2026-10-29-swfs-through-the-filesystem-provider.md)). How each kind
of instance keeps membership is left to implementation.

**Single writer.** A changeset's creator owns it, and only the creator updates it. The single writer is the user, not a
machine: from v2, the creator can attach the same pushed changeset on any of their own machines, except the default
changeset Lore created for an instance, which other machines copy instead. Single ownership removes *foreign*
concurrency: no other user ever adds a revision to the changeset, so a rewrite — moving or splitting changes — never has
to merge another person's edits, and there's never a multi-party reconciliation. A multi-writer changeset would instead
force every rewrite to account for other users' changes — syncing, merging, and conflict handling on each such rewrite —
which is exactly the cost this constraint avoids.

What single ownership doesn't remove, once v2 lets the creator attach a changeset on two of their machines, is those
machines diverging, since they're two writers of one changeset; cross-machine use is therefore sequential, not
simultaneous, kept consistent by primitives the model already has. Every update the remote sees adds revisions on top of
the changeset's latest — the revisions edits produce and the merge revisions that attaching and ground advancement
commit alike — guarded by a compare-and-swap on the changeset's latest pointer (the compare-and-swap the mutable store
already exposes for branch latest pointers, `compare_and_swap` in
[`lore-storage/src/mutable_store.rs`](../../lore-storage/src/mutable_store.rs)). Lore pushes revisions soon after it
commits them, so the remote latest stays close behind the work, and picking the changeset up on another machine is
normally a plain move to the last pushed revision — no reconciliation. The two machines truly diverge only when both
commit onto the changeset while one is offline with revisions still unpushed; on that machine's next push the
compare-and-swap fails, and it commits its unpushed changes again on top of the new remote latest, making the history
linear again locally, so that the remote still only ever sees revisions added on top of its latest. Because that
conflict is the creator's own changes against their own, the resolution is the creator's own choice, file by file, not a
multi-party merge. The guarantee is therefore precise: the changeset never reconciles another *user's* edits, and
reconciles the creator's own machines only in this rare case of divergence while offline, which the creator settles
locally before the push.

As a side benefit, a different user can copy a pushed changeset the same way — handy for ad-hoc help like "copy this
debug-logging changeset to reproduce the bug" (see *Copying a changeset*). Reading another user's pushed changeset to
copy it follows the repository's existing read permissions — anyone who can read the repository can copy a pushed
changeset, and by choosing to push it, the creator opts in to that exposure (a private changeset stays local-only). The
original stays the creator's; the copy goes to a changeset the copying user owns, on their own ground. This isn't a
collaboration channel — real collaboration still goes through committing and pushing a changeset onto a branch that
others develop on. (*Goal 4.*)

**Locks.** Changesets interact with the exclusive locks from
[`2026-06-19-successor-locks-unmergeable-files`](2026-06-19-successor-locks-unmergeable-files.md), which a branch holds
within its lock scope. A lock on a file the repository defines as unmergeable is taken for the branch a changeset will
land on: the instance's current branch, within that branch's scope. Pushing a changeset's revisions is a backup, not an
edit to any branch, so the server doesn't check it against locks. Landing a committed changeset on the branch is the
branch push the server checks, as the successor-locks LEP describes: under its strict policy, a landing whose locks the
branch doesn't hold is refused, and the changeset stays committed in the push queue (see *Committing without syncing*)
until the developer takes the locks and pushes again. Detaching a changeset releases, without concluding, the locks on
the unmergeable files it edits, other than one a committed changeset in the push queue still needs for its landing, so a
parked changeset keeps no file from anyone else; an instance that's offline sends the release when it reconnects.
Attaching the changeset takes those locks again for the branch it's attached to, each checked as any lock request is
(see *Locking against the ground*). A lock attaching can't take — because another developer took it in the meantime, or
because an edit concluded in the meantime leaves the ground behind on the file — doesn't stop the attach: the instance
reports the refusal, and the developer takes the lock later, as for any file they edit. For a file that's behind, that
means bringing in the concluded edit the refusal names, which meets the changeset's change to the file as a conflict
carrying the file's merge copies. A lock belongs to the branch that holds it, so when a switch re-grounds an attached
changeset onto another branch, the developer can move its locks with it. Within one lock scope, the developer moves them
as the successor-locks LEP describes ([Moving a lock to another
branch](2026-06-19-successor-locks-unmergeable-files.md#moving-a-lock-to-another-branch-goal-1)): each lock passes to
the branch the changeset is now on, checked as an acquisition by that branch, and is never free in between. Across
scopes, the developer takes the changeset's locks on the branch it's now on and releases them on the branch that held
them. A client takes a file's lock when the developer starts editing it, as the successor-locks LEP describes, not when
the changeset is committed; taking it automatically when a tool opens the file is the transparent locking that LEP
leaves to a later proposal ([Non-Goals](2026-06-19-successor-locks-unmergeable-files.md#non-goals)). (*Goals 3, 4, 5.*)

**Locking against the ground.** This proposal extends the successor-locks LEP's lock check to the instance that asks for
a lock. That LEP judges a lock request against the file's content at the branch's latest revision as the server holds it
([Lock acquisition](2026-06-19-successor-locks-unmergeable-files.md#lock-acquisition-goal-1-goal-3)), so moving a local
anchor changes nothing the check looks at ([Lock-denial error
surface](2026-06-19-successor-locks-unmergeable-files.md#lock-denial-error-surface-goal-6)). Committing without syncing
makes a ground that lags the branch's latest the normal state, and under that check a developer could take the lock on
an unmergeable file their ground holds at older content, edit that content, and see the landing refuse the edit as a
change both sides made. A lock request from an instance therefore names where its ground's files came from: the branch
revision it starts from, the revision a selective sync took each file from, and the revisions on the remote its
committed changesets landed as. The server accepts only revisions of the branch there, and judges caught up and ahead
against the file's content in that ground rather than at the branch's latest. An instance that hasn't synced past a
concluded edit to the file is behind, and its remedy is a sync, or a selective sync that takes the file; an edit the
instance concluded itself, through a committed changeset that landed and is still in its ground, counts, since the
ground holds that content. Because the branch's latest descends from every revision the request names, a ground that's
caught up or ahead means the branch is too, so the extension refuses everything the branch check refuses. An old
client's request names no ground, and the server judges it against the branch's latest, as that LEP describes. The lock
still belongs to the branch, and that LEP's other rules — scopes, conclusion at a push, leases, moving a lock and
enforcement policy — stay as it describes. (*Goal 9.*)

**Links and layers.** A changeset belongs to the instance, not to one repository: it holds changes anywhere in the
instance's working tree, under the mount path of a [link](../glossary.md#link) or a [layer](../glossary.md#layer) as
much as anywhere else, and a developer works with it without caring which repository a directory belongs to — to them a
link is a directory. The changes that fall in a linked repository, or in a layer's source repository, stay in that
repository, under its partition and access control, while the changeset stays one changeset with one ID across all of
them, as a branch is one branch with one ID in every linked repository it reaches ([system design,
§22.3](../explanation/system-design.md#223-pinning-auto-follow-and-branch-mirroring); `create_cascade_branch` in
[`lore-revision/src/branch.rs`](../../lore-revision/src/branch.rs)). Every operation acts on the whole changeset:
attaching and detaching it, committing onto it automatically, copying and discarding it, and committing and landing it,
which cascades into linked repositories and repins links as committing does today. In each repository the changeset's
ground is the revision the instance has of that repository, and the core invariant holds in each. Pushing a changeset
pushes the part in each repository to that repository, under its access control, so each part is readable by that
repository's readers; a part in a repository the developer can't write to stays on the instance, and `lore status`
reports it as not backed up. How the parts in each repository are tied into the one changeset is left to the
implementation. (*Goals 1, 4.*)

**Interrupted operations.** A changeset operation can change several things: committing a changeset puts it in the
ground and the push queue, gives what it leaves behind, and the default role, to a fresh one, and re-grounds the other
attached changesets; pushing lands each queued changeset and marks it landed; a sync drops the committed changesets and
commits a re-grounded revision onto each attached changeset. Lore's store doesn't write several keys at once
([ADR-00038](../developing/decisions/00038-commit-intent-orders-anchor-writes.md)), and these operations don't need to
be atomic. Each is idempotent instead: running an interrupted operation again skips every step that completed, or
applies it again without changing anything, and completes the rest, so the retry reaches the state the operation would
have reached uninterrupted. A change that landed on a branch is never landed twice, and files marked dirty after the
interruption aren't taken into it. Until the retry, the instance can be partway through: `lore status` reports the
interrupted operation, and the next operation on the same changesets that takes the write token completes it first.
(*Goals 3, 4.*)

**Reclaiming discarded changesets.** Discarding a changeset, or the sync that drops a committed one from the ground,
leaves its revisions unreachable. Lore reclaims their content by reachability, locally and on the server: content goes
once no kept revision refers to it, so whatever a committed changeset shares with the branch it landed on stays. Lore's
garbage collection today removes only content the remote also holds (the glossary's [eviction](../glossary.md#eviction)
and [compaction](../glossary.md#compaction)), so this relies on a reachability collector proposed separately. Until it
exists, a discarded changeset keeps its local storage, and the server keeps a discarded pushed changeset's revisions,
out of every listing, rather than removing them. (*Goal 4.*)

### Phasing

**v1 — the default changeset only.** The first cut ships a single changeset: the default changeset, always attached.
There are no other changesets yet — no creating, attaching, detaching, or parking additional changesets — so the working
tree is always the ground plus the default. Today's staged anchor gives way to the changeset, which holds the content —
but `lore stage` keeps its classic role of choosing which files to commit (now a flag over changeset membership), and
`lore commit` ships the whole default changeset unless some files are staged. This already delivers the unification of
marking files dirty and staging, the default changeset with automatic committing, intent-only members and the opt-in
size threshold for them, resetting within the changeset, merging, cherry-picking and reverting in the default changeset,
committing the default and landing it on the current branch, single-writer backup, local or pushed, and copying a pushed
changeset into the default changeset, which recovers work after losing a machine and picks up work started on another
(see *Copying a changeset*) — Goals 4, 5, and 8 and the full unification, so that keeping work durable no longer needs
an editor to commit it. Because there is only the default over the ground, edit attribution is trivial and the
composition and cross-branch-attribution questions (see *Edit attribution*) don't arise. Copying merges into the default
changeset and leaves the attached set as it was, so it needs no second attached changeset; and because only its own
instance writes a default changeset, no changeset in v1 has two machines writing it, so the reconciliation *Single
writer* describes for a creator's diverged machines arrives with v2. Membership is whole-file; hunk-level membership
(Goal 2) is deferred to v2. The commit delay is one setting for all files; choosing it by file type is a later extension
that neither v1 nor v2 depends on (see *Marking files dirty and committing onto a changeset*).

Committing without syncing (Goal 9) belongs in v1, since a developer on a busy branch commits the default changeset one
change after another, and it needs no second changeset: a committed change leaves the attached set and becomes a
committed changeset in the ground, so the working tree stays the ground plus the default. Keeping the committed change
as an attached changeset until it lands — the design that would pull v2's overlay of several changesets into v1 — fails
twice over. Work that follows committing routinely edits the lines just committed, which the clean-mergeability
requirement forbids between two attached changesets, so the default couldn't hold the follow-up fix. And a committed
change must never be committed again, which every attached changeset is a candidate for. Committed work belongs *under*
the attached changesets, which is what the ground is. What v1 takes on for Goal 9 is instead the push queue, landing it
on the remote latest with the server-side extension, reopening a changeset whose landing conflicts, and the sync rules
for committed changesets (see *Committing without syncing*). The landing is the server-side fast-forward merge with one
parent instead of two, merging inside files where the repository opts in, so it doesn't wait on v2.

**v2 — multiple changesets, several attached and overlaid.** The second phase adds non-default changesets and the
operations over them — creating, attaching, detaching, parking, and reassigning changes between changesets — and
overlays several in one tree at once, so the working tree becomes the ground plus the sum of all attached changesets,
and runs each merge, cherry-pick or revert in a changeset of its own (see *Merging, cherry-picking and reverting*). This
completes Goals 1 (co-resident streams), 3 (park and bring back a stream without disturbing the others), and 6 (manage
many streams cheaply), adds hunk-level membership (Goal 2), and enables Goal 7 (toggling combinations on and off).
Composition rests on the clean-mergeability requirement (above); the one residual choice is how to attribute an edit
that spans regions (see *Edit attribution*), and v1 is unaffected by it. Committing one of several attached changesets
puts it in the ground exactly as in v1, and the others re-ground onto that ground cleanly, because they were cleanly
mergeable with it, except one already in conflict with it, whose conflict becomes an ordinary conflict with the ground
(see *Ground advancement*).

### Edit attribution

The core invariant and the clean-mergeability requirement settle most of v2's attribution. Because two attached
changesets never touch the same region of a file, a file several of them hold divides into per-changeset regions over
the ground, disjoint except for a change two of them hold identically, so a change in the working tree belongs to the
changeset that holds the region it touches (and to the default for a ground region) — which is exactly what keeps
`working tree = ground + Σ(attached changesets)` satisfied. An edit touches a changeset's region when the merge would
find it conflicting with that changeset's change, so an edit that abuts a region joins that changeset rather than the
default, an edit to a change two changesets hold identically goes to both, and edits alone never make two attached
changesets clash; only ground advancement or a merge, cherry-pick or revert can, as *Ground advancement* and *Merging,
cherry-picking and reverting* describe. A scan attributes each changed region the same way, and detaching and attaching
again is clean and order-independent because the regions overlap only in identical changes, which merge cleanly. The one
case this rule doesn't decide is a single edit that spans regions held by different changesets, or a changeset region
and a ground region: whether Lore splits it at the region boundary or assigns it whole to one changeset. Either way the
sum still reproduces the working tree, so it's a policy choice rather than a feasibility blocker, and *Unresolved
Questions* lists it.

## Compatibility

- **Wire format** — Local-only changesets never touch the wire. A pushed changeset travels as its revisions and its
  latest pointer, as a branch's do, together with its changeset metadata: that it's a changeset, its name, its creator,
  whether it's local-only or pushed, its optional description, and, for a changeset Lore created as an instance's
  default, that instance. Each revision of a changeset also names its ground, the revisions that ground's files came
  from, for a revision that copying commits, the changeset and revision it copied, and for a fresh changeset's first
  revision, the changeset it continues, as revision metadata that a client which doesn't know it ignores, as it ignores
  any key it doesn't know (`RevisionMetadata::from_metadata` in
  [`lore-revision/src/revision.rs`](../../lore-revision/src/revision.rs)). A conflicted file in a changeset's revision
  names its merge copies' content in its file metadata. A v(N-1) client never sees a changeset: it appears in no branch
  listing. A landed revision is an ordinary revision with one parent, and a ground that holds committed changesets, or
  that a selective sync composed, is an ordinary revision, so neither committing without syncing nor a selective sync
  changes any serialization. The spec names the changeset, revision and file metadata keys, and the listing and landing
  requests that *Client/server protocols* describes; each is additive: a client ignores revision metadata keys it
  doesn't know, and a client facing a server without either request keeps its changesets local or falls back, as
  described there.
- **Client/server protocols** — Local-only changesets involve no protocol. Pushing a changeset needs a server that
  supports changesets: one that holds their metadata, refuses any change to a changeset from anyone but its creator — a
  push, a change to its metadata or its removal, which a repository administrator can also make, for a departed user's
  changesets, say — moves a changeset's latest pointer only to a revision on top of its current latest, by
  compare-and-swap, keeps the grounds a changeset's revisions record, and lists pushed changesets by creator. A client
  facing an older server keeps its pushed changesets on the instance, `lore status` reports them as not backed up
  off-machine, and the client pushes them once the server supports changesets; an old client talking to a new server
  never asks for a changeset and sees no change. A machine that diverged while offline commits its unpushed changes
  again on top of the remote latest and pushes those, rather than merging on the server. Copying a changeset, whether by
  its creator on another machine or by another user, fetches its latest and the ground that latest records and merges
  the net change locally, with no write access to it. What the remote holds is the changeset's history, including the
  merge revisions that attaching and ground advancement commit, and the grounds it records; the attach and detach state
  and each ground's materialization are local and never touch the wire. A recorded ground isn't an ancestor of the
  revision that records it, so pushing a changeset carries it beside the revisions. The listing by creator is a new
  request or an extension of `BranchList`, which lists branches by creator today
  ([`revision.proto`](../../lore-proto/proto/lore/revision/v1/revision.proto)) and no changeset, since a changeset isn't
  a branch. Pushing a committed changeset is a new landing request beside the branch push and its `fast_forward_merge`
  flag: it names the branch, the changeset's last revision and the ground that revision records, which the push sends
  first when the remote lacks them, and the server merges the changeset's net change onto the branch's latest as a
  revision with one parent, inside files where the repository opts in and whole files otherwise, creating the branch
  first when the remote lacks it. It refuses on a conflict or on a lock the branch doesn't hold, saying which, so the
  client knows whether to reopen the changeset, and retries on a lost compare-and-swap of the latest pointer, as its
  fast-forward merge does today; the response names the revision the change landed as. An old client never sends the
  request and sees no change. A new client facing a server without it falls back: it writes the changeset's net change
  as a revision on the branch revision the ground starts from and pushes that through today's two-parent fast-forward
  merge, and the committed changeset stays in the ground, landed as the merged revision, until the next sync.
- **On-disk format** — Additive for the repository's stores, one-way for an instance. An instance stores a changeset's
  revisions and latest pointer with the machinery it uses for a branch's, together with the changeset metadata *Wire
  format* lists; no branch listing shows a changeset, and any number of them leaves regular branches untouched.
  Per-instance state also keeps which changeset is the default, the instance's own setting for pushing, if any, the
  attach and detach state, each file's membership (full or intent-only), and the files marked dirty since each
  changeset's latest — local to the instance, not part of the changeset's history — and the ground's committed
  changesets in the order they were committed, each with the revision it landed as once it has, while the instance's
  anchor names the revision that holds the ground with them. Changeset membership replaces the per-file *dirty* flag
  from [`2026-05-03-modified-file-tracking`](2026-05-03-modified-file-tracking.md), so existing dirty state migrates
  into the default changeset on upgrade. An upgraded Lore reads existing repositories. Upgrading an instance is one-way:
  Lore blocks an older client from using it, and the Migration Plan covers rolling back.
- **CLI and public API** — New surface for creating, listing, attaching, detaching, moving or copying changes between
  changesets, committing onto them, committing them, reopening a committed one and discarding them, through a dedicated
  `lore changeset …` command group, listed separately from `lore branch` and marked attached or detached. `lore status`
  reports every attached changeset, the changes it holds and its pending work — the files marked dirty but not yet
  committed onto it, the revisions not yet pushed, and the last push that failed — rather than reading dirty flags; the
  default changeset's changes match today's `lore status` output. The Lore library and the service process also emit an
  event to the tool using them each time Lore commits onto a changeset, and for each push's result. `lore dirty` marks
  files changed as today, on the changeset that holds each file or on the default changeset; from v2 it can override the
  default for one call or for every call of the calling process, and it reports to the caller each file that went to
  another changeset holding it. It can also make a member intent-only, and it commits nothing and pushes nothing. From
  v2, `lore changeset set-default <id>` makes an attached changeset the instance's default. `lore changeset commit`
  commits onto a changeset at once, with an optional message. `--scan` reconciles the file system against the attached
  changesets, marking each changed file dirty on the changeset that holds it or, for a file no attached changeset holds,
  on the default changeset. `lore stage` marks which members of a changeset to include when committing it — staging a
  modified file no changeset holds first makes it a member of the default changeset — and `lore unstage` is its inverse,
  deselecting a file (distinct from resetting, which drops the change). `lore commit` commits the default changeset, or,
  from v2, a changeset it names: the whole changeset when nothing is staged, where it fails today, or only the staged
  files, carrying the rest forward in a fresh changeset. It writes no branch revision and so reports none: it puts the
  changeset in the push queue and doesn't move the branch's local latest, and it no longer refuses when the branch's
  latest has moved past the instance's revision — so the `BranchAdvanced` refusal goes away, and a script that relied on
  it to force a sync before committing no longer gets one. `lore push` lands the push queue on the remote latest, first
  in, first out, stopping at the first refused landing, and creates the branch on the remote when it lacks it. It lands
  even when the remote has moved on, by default, where today it refuses unless given `--fast-forward-merge`
  ([`lore-client/src/cli/commands/branch.rs`](../../lore-client/src/cli/commands/branch.rs)); the flag stays as an alias
  for the default, so scripts that pass it keep working, and a new flag, which the spec names, keeps today's refusal for
  a script that relies on it. Lore no longer refuses `lore sync` while files are staged: it re-grounds them with the
  default changeset and leaves them staged, so a script that relied on that refusal no longer gets it. It still refuses
  while a merge, cherry-pick or revert is pending, and it refuses, as a switch and a selective sync do, while the push
  queue holds a changeset that hasn't landed, naming it. Merging, cherry-picking and reverting keep their commands; in
  v1 the pending result is the default changeset's staged members, and from v2 it's a changeset of its own that the
  `lore changeset` listing shows. `lore status` reports the ground's committed changesets, which of them are still in
  the push queue and the revision each of the others landed as, and `lore changeset reopen` moves a queued changeset
  back into attached work, with those queued behind it, as a push does on a conflict. `lore history` shows a branch's
  revisions as today, so a committed changeset appears there only once it has landed, as the revision it landed as. The
  revision graph API's record of where an instance stands on a branch
  ([`2026-10-23-low-level-revision-graph-api`](2026-10-23-low-level-revision-graph-api.md)) reports the branch revision
  the instance's ground starts from, with a new field listing its committed changesets, with the revision each landed
  as, and, for a ground a selective sync composed, which files came from which revision; it never reports the ground
  revision itself, so a pipeline that guards a branch's latest still reasons only about branch revisions. A new
  `lore file resolve <file>` settles a conflicted file in whichever changeset holds it, clearing its *conflicted* flag
  and committing the resolved content onto that changeset, after which committing the changeset accepts it;
  `lore file resolve mine` and `lore file resolve theirs` take one side, `lore file unresolve` marks a file conflicted
  again, and `lore branch merge resolve` and `lore branch merge unresolve` stay as aliases so scripts keep working.
  Creating a changeset names it and gives it the instance's or the repository's setting for pushing, and configuring one
  switches it between local-only and pushed; configuring the instance sets or clears its own setting, and `lore clone`
  can set it to local-only from the start; every `lore changeset` command that takes a changeset accepts its ID or its
  name, as *Names* describes. `lore changeset list --remote` lists pushed changesets by creator, and
  `lore changeset copy <id>` copies one — the creator's own from another machine, or another user's — into the default
  changeset in v1, or into a new changeset from v2; from v2, `lore changeset refresh <id>` refreshes a copy from its
  source. `lore changeset discard <id>` removes a changeset — detaching it first if attached, dropping its metadata and
  history (recoverable until it's reclaimed, as *Reclaiming discarded changesets* describes), and, for a pushed
  changeset, requesting its removal from the remote; the instance's default changeset can't be detached or discarded
  while it's the default, only cleared by resetting its changes, while one Lore created for another instance, such as a
  lost machine's, can be discarded. A command converts an upgraded instance back for an older client, as *Migration
  Plan* describes. Each refusal this proposal adds — an ambiguous changeset name, committing a conflicted changeset,
  attaching a changeset that clashes, refreshing a copy that holds changes of its own, an operation while an interrupted
  one is pending, a sync or switch while a merge, cherry-pick or revert is pending or while the push queue holds a
  changeset that hasn't landed, and a landing refused for a conflict or a lock — reports an error code of its own that a
  script can test for, which the spec assigns. Every `lore changeset` operation, `lore file resolve`, and every event
  this proposal adds is part of the C API (`lore-capi`) and the JS bindings, as the CLI's other commands are. The
  service process carries the same commands and events between a tool and the instance, so a client and service that
  disagree on them are incompatible, which the version handshake that
  [ADR-00025](../developing/decisions/00025-service-version-compatibility.md) describes refuses up front; Lore refuses
  an older service an instance a newer Lore upgraded, as it refuses any older Lore.
- **Glossary** — The proposal changes the glossary's entries for *commit* (committing onto a changeset, and committing a
  changeset, which puts it in the push queue rather than making a revision the branch's local latest, and the whole
  changeset when nothing is staged), *push* (landing the push queue on the remote latest, besides sending a pushed
  changeset's revisions), *dirty* (a mark that makes a file a member of a changeset), *stage* (choosing which members of
  a changeset to commit), *resolve* (settling a conflict in whichever changeset holds it, with `lore file resolve`),
  *fast-forward merge* (landing a committed changeset as one revision, by default, and inside files where the repository
  opts in, with `--fast-forward-merge` an alias), *base revision* (the revision a three-way merge calculates each side's
  changes from: usually the nearest common ancestor, and for a changeset the ground it records), *scan* (reconciling
  against the ground and the attached changesets, and marking each change dirty on a changeset), *unresolve* (with
  `lore file unresolve`, in whichever changeset holds the conflict), *mine* and *theirs* (in a changeset's conflict with
  the ground, the changeset's version and the ground's), *shared store* and *repository instance* (instances keep
  changesets rather than staged state), *conflict* (also from attaching, ground advancement and copying, and committed
  onto a changeset as its state), *merge copy* (a conflict in a changeset names its merge copies in the conflicted
  file's metadata, and Lore writes them wherever it materializes the conflict), *reset* (resetting a file in a changeset
  drops its change in a new revision of the changeset), *unmergeable file* (also a file whose content Lore can't merge
  as text), *lock (v)*, *caught up*, *ahead* and *behind* (judged, for a lock request from an instance, against the
  file's content in the instance's ground), *latest* and *branch point* (a changeset has them too), and *anchor* and
  *staged revision* (the staged anchor gives way to the changeset), and adds entries for *changeset*, *default
  changeset*, *attach*, *detach*, *re-ground*, *copy* (a changeset), *refresh* (a copy), *ground*, *committed
  changeset*, *push queue*, *reopen*, *member*, *intent-only*, *commit delay*, *land*, *net change* and *clash*.
  *Changeset* takes over a word Lore uses loosely today for a set of changes, in
  [ADR-00021](../developing/decisions/00021-view-independent-merges-and-subtree-grafting.md) and in two doc comments in
  [`lore/src/file.rs`](../../lore/src/file.rs); those move to other words, *set of changes* and *staged files*. A
  Mercurial changeset is a revision, which a Lore changeset isn't (see *Prior Art*). The [canon language
  page](../developing/doc-standards/canon/language.md), which maps `shelve`, `unshelve` and `stash` to no Lore analog
  and points to a branch, points to changesets instead.
- **Configuration** — Adds four repository settings: whether changesets are pushed, off by default and kept in the
  repository metadata, which each changeset takes when it's created unless its instance sets its own, and can then
  change on its own; an opt-in size threshold above which Lore makes members intent-only, unset by default and kept in
  the repository metadata so an administrator can set it to control how much data in-progress work sends to the server;
  the commit delay after which Lore commits onto a changeset automatically, where zero turns automatic committing off,
  and which an instance can override; and whether the server merges inside files when it lands a committed changeset on
  a branch's latest, off by default and kept in the repository metadata, so an administrator decides whether the server
  takes on text merges. An existing repository without them uses the defaults.
- **Per-process changeset choice** — From v2, a caller names the changeset its new changes go to for every call its
  process makes (see *Choosing where new work goes*), by a means such as an environment variable that the CLI and the
  library read. Tools and agents depend on it, so the spec names it, and it stays stable across releases.
- **Notifications** — Unchanged: the remote publishes `branch_pushed` for a branch push, a landing included, and nothing
  for a changeset push, so an older subscriber sees no changeset and automatic committing publishes nothing.
- **Successor locks** — Extends the lock check of
  [`2026-06-19-successor-locks-unmergeable-files`](2026-06-19-successor-locks-unmergeable-files.md) for an instance, as
  *Locking against the ground* describes: a lock request names where the instance's ground's files came from, and the
  server judges caught up and ahead against the file's content there instead of at the branch's latest, so a sync
  becomes the remedy for an instance that's behind, where that LEP says a local sync changes nothing the check looks at.
  The ground is a new, additive part of the lock request: a server without the extension ignores it and judges the
  branch's latest, refusing what it refuses today, and the landing still refuses a stale edit to an unmergeable file; an
  old client's request names no ground and is judged as today. Detaching and attaching a changeset release and take its
  locks through that LEP's own release and acquisition, so they need nothing more from the server. Every other rule of
  that LEP stays as it describes.
- **Copy-on-write clone** — A clone that
  [`2026-10-31-copy-on-write-instance-clone`](2026-10-31-copy-on-write-instance-clone.md) makes also copies the source's
  changesets, as *Cloning an instance* describes, so its state still equals the source's, changesets included.

## Non-Functional Considerations

- **Concurrency** — Marking a file dirty costs what it does today and writes only local state. Committing onto a
  changeset, attaching and detaching, and committing a changeset acquire the repository write token, gaining exclusive
  access and serializing against every other write operation, including those of other callers; reads such as
  `lore status` need no token ([ADR-00026](../developing/decisions/00026-concurrent-read-only-instance-operations.md),
  [ADR-00030](../developing/decisions/00030-exclusive-repository-lock-holders.md)). Several changesets may be attached
  while Lore commits onto them automatically, each time taking the token in turn. Pushing a changeset's revisions runs
  after Lore commits them, and holds up no other operation while it uploads. Attaching and ground advancement either
  complete under the token or refuse having changed nothing — a ground conflict becomes the changeset's marked state
  (*Conflicts are first-class*) rather than holding a resolution lock — so there's no mid-resolution window to
  serialize. Across the creator's own machines, a pushed changeset's latest pointer only moves to a revision on top of
  its current latest, by compare-and-swap; a push that loses the compare-and-swap commits its unpushed changes again on
  top of the new latest and pushes those, rather than merging on the server, keeping the changeset linear (see *Single
  writer*). Landing a committed changeset advances the branch's latest by the same compare-and-swap as any push. When
  another revision wins the race, the landing merges again onto the new latest and retries, so developers pushing onto
  one branch at once serialize on its latest pointer and each change lands as one revision. A push lands one committed
  changeset at a time, in order, so a developer's own changes never race each other.
- **Memory** — Materializing and overlaying net changes must reuse Lore's streaming, sparse Merkle model, streaming
  rather than buffering whole-tree state when attaching or detaching a changeset.
- **Statelessness** — Introduces per-instance persistent state (the changesets, their attach state, the instance's own
  setting for pushing, the files marked dirty since each one's latest, the staged files, the ground's committed
  changesets and the order of the push queue, a record of an interrupted operation and the last push that failed), held
  by the same machinery that backs today's anchor. It adds two pieces of process-level state: the long-running Lore
  process that received the marks holds a timer for each changeset until it commits onto it, and from v2 a caller's
  choice of changeset for every call its process makes lives in that process, never in the instance. Losing either loses
  nothing: the marks are on disk and the next command that takes the write token after the delay commits them, and a
  restarted caller names its changeset again.
- **Determinism** — The net change of a changeset — the two-way diff between the current ground and its latest — and the
  result of committing it must be deterministic for the same inputs. Composition of several attached changesets is
  order-independent **by requirement**: two attached changesets that touch the same file must be cleanly mergeable
  (non-conflicting), so overlaying them in any order yields the same working tree. The one exception is a clash that
  ground advancement causes, which Lore makes the conflicted state of the more recently attached changeset, so the
  working tree then depends on the attached changesets and the order they were attached in, and on nothing else (see
  *Ground advancement*). A clash with a merge, cherry-pick or revert doesn't depend on order: the changeset it clashes
  with always carries it (see *Merging, cherry-picking and reverting*). Which revisions committing automatically creates
  depends on when files are marked dirty, but a changeset's net change doesn't. A landed revision is determined by the
  committed changeset's recorded ground, its net change and the latest it lands on; which latest it lands on depends on
  the order changes reach the branch, as it does for every push.
- **Server load** — The server lands every committed changeset when it's pushed, a three-way merge along the changed
  paths that it retries when it loses the compare-and-swap and that needs no merge when the ground is still the latest,
  where today it merges only when the pusher asks for a fast-forward merge; in a repository that opts in to merging
  inside files, the landing also reads and text-merges each file both sides changed. Beyond that, only pushed changesets
  add load, and only where a repository turns pushing on or a developer makes a changeset pushed. Lore commits onto a
  changeset once the commit delay passes after the last mark, on request, or before an operation that rewrites the
  working tree, so a pushed changeset sends a revision per burst of edits rather than per save, and nothing while its
  files don't change. Deduplication stores the unchanged parts of each file once, and an administrator bounds the volume
  further with the intent-only size threshold (see *Intent-only members and large files*).
- **Durability** — Work reaches the instance's store when Lore commits it onto its changeset, and leaves the machine
  when the push of that revision succeeds or, in a local-only changeset, when the committed changeset lands; until then
  `lore status` reports it as not yet committed or not yet pushed (see *Marking files dirty and committing onto a
  changeset*). A file marked dirty but not yet committed onto its changeset, and an intent-only member, exist only in
  the working tree, as every change does today.

## Migration Plan

The transition runs in four phases, each a step a repository takes on its own schedule, and it's part of the proposal,
not deferred.

1. **Lore learns to refuse an instance it can't read.** A Lore release that refuses an instance in a format newer than
   it knows ships first, and reaches developers before changesets do, since no release in use today refuses an instance
   by its format (see *Risks and Assumptions*). Nothing else changes.
2. **Servers upgrade.** A repository's server gains support for changesets — their metadata, the listing by creator, the
   landing request and judging a lock request against the ground it names — before its developers get a client with
   changesets (see *Risks and Assumptions*). Clients see no change: an older client never asks for a changeset or a
   landing.
3. **Clients upgrade.** A new client upgrades an instance the first time it uses it, and the upgrade is one-way.
   Existing per-file dirty state becomes membership in the default changeset, and any staged files become that
   changeset's staged files, so both uncommitted work and the choice of what to commit are preserved; what goes away is
   the staged anchor as a structure of its own, not staging itself. A merge, cherry-pick or revert pending at the
   upgrade becomes the default changeset's pending operation, with its result as staged members and its conflicts in the
   changeset's forms. That default changeset starts local-only even in a repository that pushes changesets, so the
   upgrade publishes none of the work that was uncommitted when it ran. `lore status`, `lore dirty`, `lore stage`,
   `lore unstage`, `lore commit`, `lore sync` and `lore push` change as *CLI and public API* describes. Lore refuses an
   older client the upgraded instance, since it can't read the changesets that now hold the instance's dirty and staged
   state; an older client on another instance is unaffected. Against a server that hasn't upgraded, the new client keeps
   pushed changesets on the instance and reports them as not backed up, and lands committed changesets through today's
   two-parent fast-forward merge, as *Client/server protocols* describes.
4. **Repositories opt into pushing.** An administrator turns on the repository setting for pushing changesets and, where
   needed, sets the intent-only size threshold; independently, they can opt the server in to merging inside files when
   it lands a revision. Every changeset created from then on takes the setting, unless its instance sets its own, so
   each instance follows the next time its default changeset is committed, an upgraded instance once the default
   changeset the upgrade created is; its developer can make that changeset pushed sooner to back up the work from before
   the upgrade (see *The default changeset*).

How each client works with each server, across the phases:

| | Server without changesets | Server with changesets |
|---|---|---|
| **Older client, instance not upgraded** | Works as today. | Works as today, and never sees a changeset, since changesets appear in no branch listing. |
| **Older client from phase 1 on, upgraded instance** | Lore refuses it. | Lore refuses it. |
| **Client from before phase 1, upgraded instance** | Sees the instance's dirty and staged state as it was at the upgrade, missing every change since, until a `lore status --scan` (see *Risks and Assumptions*). | The same. |
| **New client** | Changesets work on the instance; pushed ones stay local, and `lore status` reports them as not backed up; a revision committed without syncing lands as today's two-parent merged revision. | Full behavior: pushed changesets reach the remote, the server refuses any change to one from anyone but its creator, copying works, and a revision committed without syncing lands as one revision. |

**Rollback.** Each phase has its own signal that it went wrong and its own way back.

- **Clients (phase 3).** The signals are automatic committing or pushing that keeps failing, which `lore status` reports
  as the last push that failed; interrupted operations that don't complete; an instance's local store growing past what
  its work explains; and a developer who needs a tool only the older client supports, which Lore then refuses the
  upgraded instance. Rolling back means cloning a fresh instance with the older client, or converting the instance back
  with a command the new Lore provides, which turns the attached changesets' members back into dirty and staged files
  and refuses while a changeset holds changes the older client couldn't reach and the remote doesn't hold, the push
  queue included. Converting back an instance whose ground holds landed committed changesets leaves it on the revision
  holding that ground; the older client's `lore commit` is then refused as behind the branch's latest, as committing
  after a fast-forward merge is today, and a sync to the latest brings the instance back onto the branch, since the
  latest contains every landed changeset. Pushed changesets stay on the server through a client rollback.
- **Servers (phase 2).** The signals are server load from landings and listing requests, and push errors. Rolling back
  means returning to a server without changesets: clients then work as against any such server, keeping pushed
  changesets on the instance, reporting them as not backed up and landing through today's two-parent fast-forward merge,
  as the matrix above shows. The changeset revisions the server already stored stay in its store, unseen by the older
  server, since the change to the repository's stores is additive.
- **Pushing (phase 4).** The signal is server storage or load growing from changeset pushes. Turning the repository
  setting off makes every changeset created from then on local-only, unless its instance sets its own; changesets
  already pushed stay pushed until their developers switch them or commit them, and their content stays on the server
  until the reachability collector reclaims it. Turning off merging inside files returns landing to whole files.

## Security Considerations

Local-only changesets don't change the trust model — they never leave the instance, so no malicious peer or crafted
repository can observe or influence them beyond what's already possible for local working state. Pushed changesets send
in-progress work and its membership to the remote — only where the repository turns pushing on or a developer makes a
changeset pushed, with local-only changesets and intent-only members as the opt-out. The server enforces single-writer
ownership, so a malicious peer can't alter another user's changeset; the most it can do with its own is offer a net
change that a user explicitly copies and resolves — and read access to a pushed changeset follows the repository's read
permissions, no broader — no different in trust terms from using any branch. A repository administrator can remove
another user's pushed changeset, such as a departed user's, but can't push to it. The creator identity and the
local-only or pushed setting of a changeset become integrity-sensitive metadata. Landing has the server write the landed
revision on the pushing user's behalf, as its fast-forward merge does today, from content the user already has the right
to push onto that branch; it grants no write the user didn't have, and a protected branch refuses it as it refuses any
push. A lock request names the requesting instance's ground, which the server can't verify the instance holds; naming
revisions the instance doesn't hold gains it nothing, since the server accepts only revisions of the branch and a ground
that's caught up there means the branch is too, as the successor-locks check already requires.

## Privacy Considerations

Local-only changesets expose no new data to other parties — their revisions stay on the developer's machine. A pushed
changeset exposes its whole history — in-progress content, file paths, and the timing of automatic committing — to the
remote, where it serves as the creator's backup and cross-machine store, and to everyone who can read the repository:
Lore restricts reading only at the partition, the repository, so a changeset has no reader restriction of its own. A
changeset push publishes no notification, unlike a branch push, which names the pusher to the repository's subscribers
(`branch_pushed` in
[`lore-server/src/grpc/handlers/branch_push.rs`](../../lore-server/src/grpc/handlers/branch_push.rs)), so subscribers
aren't told each time someone's work is backed up. Making a local-only changeset pushed exposes everything committed
onto it before. Pushing a changeset also pushes the ground it records when the remote lacks it (see *Ground and branch
point*), so it exposes the content of revisions the developer hasn't pushed themselves: committed changesets still in
the push queue, and the revisions of a branch they never pushed that the changeset is grounded on. A changeset with
changes under a link or a layer exposes each repository's part to that repository's readers, since each part is pushed
to its own repository. This exposure is opt-in: changesets stay on the instance unless the repository turns pushing on
or a developer makes one pushed. Upgrading publishes nothing either: the default changeset an upgrade creates from an
instance's uncommitted work starts local-only, even in a repository that pushes changesets. In a repository that turns
it on, it's the **default**: unless the developer makes a changeset or their instance local-only, their entire working
tree reaches the remote a commit delay after each edit — a deliberate trade of privacy for durability, and more than
landing a changeset reveals. Intent-only members never reach the remote before the changeset is committed, and their
membership never leaves the instance. In the side-benefit case where a teammate copies a changeset, that content reaches
the teammate too. `lore changeset discard` removes a changeset locally and requests its removal from the remote when
it's pushed; the reachability collector reclaims its content once that collector exists, and until then the remote keeps
it, out of every listing (see *Reclaiming discarded changesets*).

## Risks and Assumptions

**Assumptions**

- **Assumption:** developers want streams *co-resident* in one tree, not merely cheaper branch switching — *invalidated
  if:* users only ever work one stream at a time, in which case separate instances, sharing a store, already suffice.
- **Assumption:** carrying a conflict between a changeset and the ground as deferred, first-class state (rather than
  resolving it when attaching) is an acceptable model — *invalidated if:* developers discard conflicted changesets more
  often than they resolve them, or conflicted changesets accumulate across syncs.
- **Assumption:** a delay after the last file marked dirty is a good enough cadence for committing automatically —
  *invalidated if:* editors mark files dirty without pause for long stretches, so the delay rarely passes and work goes
  uncommitted, in which case automatic committing also needs a longest wait after the first mark.
- **Assumption:** an instance keeps the repository's definition of unmergeable files locally and consults it without
  asking the server, so attaching, attributing an edit and copying apply the definition the server applies, offline
  included — *invalidated if:* only the server can consult the definition, so an instance classifies by content alone
  until it next reaches the server, and a text file the repository defines as unmergeable can take hunk membership or
  end up in two changesets in the meantime.
- **Assumption:** a reachability collector, proposed separately, reclaims content that no kept revision refers to,
  locally and on the server — *invalidated if:* it doesn't arrive, so discarded and committed changesets keep their
  storage indefinitely, locally and on the server.
- **Assumption:** teams that push without syncing accept that the revision on the branch combines their change with
  revisions they never built locally, as a Perforce submit and today's server-side fast-forward merge already do —
  *invalidated if:* those teams need the landed revision to equal the tree the developer tested, which only a sync
  before pushing provides.

**Risks**

- **Risk:** a changeset shares machinery with branches yet behaves additively, unlike a mutually exclusive regular
  branch, so the two could blur — *mitigation:* a changeset isn't a branch: it's named distinctly (*changeset*, never
  "branch"), no branch operation applies to it, no branch listing shows it, and it has its own listing and command
  group.
- **Risk:** committing automatically floods the local store with short-lived revisions — and in v2 a single save can
  lead Lore to commit onto *every* attached changeset that changed, multiplying the volume by the number of attached
  changesets — *mitigation:* the commit delay turns a burst of saves into one revision, a repository that opts in to the
  intent-only size threshold keeps large files' content out of the changesets' revisions, Lore can coalesce a
  changeset's revisions it hasn't pushed yet, never a pushed one, since the remote only ever sees revisions added on top
  of its latest (see *Single writer*), and Lore reclaims a changeset's revisions once it's discarded, or committed and
  dropped from the ground (see *Reclaiming discarded changesets*); together these must bound the volume per save times
  the number of changesets, not just one changeset's.
- **Risk:** committing a changeset from another of the creator's machines leaves out its intent-only members, whose
  membership and content stay on the instance that marked them — *mitigation:* accepted; that instance keeps reporting
  them in `lore status` as members not yet committed, and a developer moving between machines can commit them onto the
  changeset as full members first.
- **Risk:** in a repository that pushes changesets and sets no size threshold, every version of a large file that
  outlasts the commit delay reaches the server — *mitigation:* deduplication stores the unchanged parts of a file once,
  and an administrator opts the repository in to the intent-only size threshold when that influx needs bounding.
- **Risk:** in a repository that pushes changesets, an instance a build machine or a container clones would push the
  tracked files its builds rewrite — *mitigation:* the clone for such an instance sets its own setting to local-only,
  which every changeset Lore creates on it takes (see *Local-only or pushed*).
- **Risk:** the proposal relies on blocking an older Lore client from using an instance the new one upgraded, and no
  Lore release in use today refuses an instance by its format, since the one format version Lore checks belongs to the
  local immutable store
  ([`lore-storage/src/local/immutable_store/info.rs`](../../lore-storage/src/local/immutable_store/info.rs)), not to an
  instance — *mitigation:* accepted; the means of blocking the downgrade ships before changesets do, as the first phase
  of *Migration Plan*, and a client downgraded past it would see the instance's dirty and staged state as it was at the
  upgrade, missing every change made since until a `lore status --scan`.
- **Risk:** developers get a client with changesets while their server predates them, so their changesets go without
  off-machine backup until the server upgrades — *mitigation:* `lore status` reports them as not backed up, and
  *Migration Plan* upgrades servers before clients.
- **Risk:** copying leaves the source changeset's changes in place, so a developer who picks work up on another machine,
  or clones an instance, holds the same change in two changesets and can commit it from both — *mitigation:* accepted,
  as Perforce's [`p4 unshelve`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_unshelve.html) also leaves its
  source in place; once the work carries on from the copy, the developer resets the source's changes, or discards the
  source when its instance is gone.
- **Risk:** an instance that commits and pushes for a long time without syncing accumulates landed committed changesets
  in its ground, and its ground drifts further from every revision on the branch, so what the developer runs diverges
  from what others see — *mitigation:* `lore status` reports the committed changesets and how far the ground's revision
  is behind the latest, and a sync to the latest drops them all at once.
- **Risk:** a push queue that can't drain — a lock another developer holds for days on a file a queued changeset edits,
  say — keeps the instance from syncing or switching — *mitigation:* `lore status` and the refused sync name the queued
  changeset and why it didn't land, and reopening it on request moves it back into attached work, after which the
  instance can sync.
- **Risk:** while a merge on a branch resolves a conflict in a file outside the view as theirs, the same handling drops
  a changeset's own change to that file without the developer seeing the conflict — *mitigation:* accepted, as a merge
  on a branch drops the branch's change the same way; the change remains in the changeset's earlier revisions, from
  which the developer can recover it, and a change to how branches handle such a conflict applies to changesets too.

## Drawbacks

- Multiple simultaneously materialized changesets are a working-tree model no other Lore command assumes, so the change
  reaches staging, status, sync, and branch operations.
- A ground that holds committed changesets, or that a selective sync composed, is a revision no branch contains, so
  `lore status` and the revision graph API report an instance's position as a branch revision plus its own committed
  changesets or files synced to other revisions, not as one revision (see *CLI and public API*).
- Folding the staged anchor into the changeset model changes behavior scripts and integrations can rely on:
  `lore commit` ships the whole changeset when nothing is staged, writes no branch revision and no longer refuses when
  the branch has moved on, `lore push` lands rather than refuses when the remote has moved on, `lore sync` no longer
  refuses while files are staged, and `stage` and `unstage` become selectors over changeset membership.
- An instance whose ground holds an unmergeable file at content older than a concluded edit has to sync that file before
  it can take the file's lock, so editing such a file still waits for a sync.
- Detaching a changeset gives up the locks on the unmergeable files it edits, so even a brief park lets another
  developer take one, and taking it back can mean resolving a conflict with their concluded edit.
- A sync or switch waits until every committed changeset has landed, so a developer who committed offline can't sync
  until they reconnect and push, or reopen what they committed.

## Alternatives Considered

### A primitive with its own history and storage

Model each stream as a new first-class object with its own history, storage and transfer, apart from the machinery
branches use, like a Perforce pending changelist.

*Rejected because:* a separate primitive needs its own history format, storage and transfer, a second surface for
servers and clients to keep compatible. On branch machinery, a changeset's revisions are ordinary revisions: they
deduplicate against branch content, push and fetch over the existing protocol, and land on a branch without conversion.
This proposal makes a changeset a concept of its own, but builds it on that machinery.

### Changesets as a kind of branch

Make a changeset a branch of its own category, as Lore's personal branches are
([`lore-revision/src/branch.rs`](../../lore-revision/src/branch.rs)), so that branch operations and storage serve it
unchanged.

*Rejected because:* most of this proposal's rules keep branch behavior away from changesets — no branching off one, no
merging to or from one, no branch listing, no switching to one, a single writer — so every branch operation would need
an exception for changesets, and the two concepts would blur.

### Multiple instances over a shared store

Use one instance per stream over a shared store, as Lore already supports ([Run parallel instances over a shared
store](../how-to/run-parallel-instances-over-a-shared-store.md)).

*Rejected because:* each instance is a separate on-disk working tree, so streams are never co-resident; two streams
can't overlay in the *same* file, and the developer manages an instance per stream, which costs a full working tree
unless the file system can clone one
([`2026-10-31-copy-on-write-instance-clone`](2026-10-31-copy-on-write-instance-clone.md)); even a cheap clone keeps each
stream in a tree of its own.

### Selective staging when committing

Keep one undifferentiated set of changes and separate streams by staging some of them just before committing.

*Rejected because:* staging is file-granular and marks one set of files to commit next ([system design,
§15.5](../explanation/system-design.md#155-staging-as-recorded-intent)); it preserves no grouping while work continues,
can't park a stream, and offers no path to move a stream to another branch.

### A single stack of parked work, like Git's stash

Add a stack of parked work, like Git's `stash`.

*Rejected because:* parked work leaves the working tree, so it's never co-resident with the work still in progress, and
each entry is one snapshot with no history of its own that stays on the machine. Git's stash keeps several entries with
messages, stashes single hunks and applies on another branch ([`git stash`](https://git-scm.com/docs/git-stash)), yet it
only parks work; it doesn't keep streams apart while they're live.

### Ordered changesets that may conflict

Put attached changesets in a strict order instead of requiring them to be cleanly mergeable, so a changeset can overlap
those below it and carry the overlap as its conflicted state, as a reviewer's own design of the same idea did ([raised
in this proposal's public discussion](https://github.com/EpicGames/lore/pull/74#issuecomment-4907103547)).

*Rejected because:* the working tree would depend on attach order, detaching or toggling a changeset in the middle would
re-merge every changeset above it and could surface new conflicts there, and an edit in an overlapping region would have
no clear owner. That works against toggling (Goal 7) and against the order-independence *Determinism* relies on.
Ordering belongs to stacks instead, where a changeset's order is its ground, and is left to the later proposal *Stacking
changesets* describes. This proposal uses attach order only for a clash that ground advancement causes, and only in the
files that clash, so that a sync never blocks on it (see *Ground advancement*).

### Refuse a ground advancement that makes two changesets clash

Refuse a sync or switch that would make two attached changesets clash, changing nothing and naming the changesets and
files, so the developer reassigns, commits or detaches a change first, as attaching refuses a clash.

*Rejected because:* it blocks a sync on how the developer has organized their own work, at a moment they may need the
new ground, where Goal 8 wants a conflict set aside as committed state rather than holding up other work.

### Merge copies as files in the changeset, or none for a mergeable file

Commit each conflict's merge copies onto the changeset as files beside the conflicted file, or give a mergeable file's
conflict only its conflict markers, with no merge copies or with copies left on disk outside the changeset, as a merge
leaves them today.

*Rejected because:* as files, the merge copies would enter the changeset's tree, three entries per conflict that every
repository's ignore filter keeps out of scans everywhere else, and every operation on the changeset would carry them
like its content. With none, a conflict in a changeset would lose the full sides a merge gives merge tools and
developers today, and copies left only on disk wouldn't reach another machine with the conflict and would go stale when
the changeset is re-grounded or detached. Naming them in the conflicted file's metadata keeps them out of the tree while
every attach can write them.

### Push changesets by default

Push every changeset unless its developer makes it local-only, as this proposal's first draft did with the default
changeset.

*Rejected because:* it publishes in-progress work to every reader of the repository without anyone deciding to — on
upgrade, every developer's existing uncommitted work at once — and leaves an administrator no control over how much
in-progress work reaches the server. A repository that wants every developer's work backed up turns pushing on, and
every changeset created there is pushed, except on an instance that sets its own setting to local-only.

### Commit onto the changeset whenever a file is marked dirty

Have `lore dirty` itself commit the file's content onto its changeset, and push it, as this proposal's first draft did,
with options on `lore dirty` to keep a revision local or leave a file's content out.

*Rejected because:* marking a file dirty is today a local flag update, so that editors and watchers can report every
save cheaply ([system design, §15.7](../explanation/system-design.md#157-fragments-when-committing-not-when-staging));
committing and pushing on every mark would make each save wait while Lore writes a revision and sends it to the remote.
A choice per mark to keep a revision local also can't work on a linear history, where pushing a later revision pushes
the earlier ones ([raised in this proposal's public
discussion](https://github.com/EpicGames/lore/pull/74#issuecomment-5128845784)).

### Keep a committed changeset attached until the ground contains it

After committing, keep the changeset attached in a *committed* state, overlaid beside the default changeset rather than
in the ground, until a sync brings in the revision it landed as.

*Rejected because:* the committed change would be a peer of the default changeset, and work that follows committing
routinely edits the lines just committed, which the clean-mergeability requirement forbids between two attached
changesets. It would also need a changeset that's attached yet never committed, committed onto, or attributed to — a
changeset in name only — and would pull v2's overlay of several changesets into v1 for a case the ground already covers.

### Land as a merged revision, and stay on the revision committed

Keep today's commit onto the branch's local latest and the server-side fast-forward merge, which writes a merged
revision with the pushed revision as its second parent, and leave the instance on the revision it committed, which the
branch's history then contains.

*Rejected because:* it keeps the ground a revision of the branch, but adds a merged revision to the branch every time a
developer commits without syncing. On a trunk where most changes are committed that way, nearly every change then takes
two revisions, and the branch's history becomes a series of one-revision side lines merged back in. Lore keeps the
merged revision only as the fallback against a server without the landing request (see *Compatibility*).

### Commit onto the branch's local latest

Land a committed change on the branch's local latest when committing, merging on the client, and land that revision
again on the remote latest when pushing, as this proposal's earlier draft did.

*Rejected because:* the instance's branch would then hold revisions the remote never gets. When the remote moves on
before the push, as it does on a busy branch, the push lands the change again as a different revision, so one change has
two revisions, and the instance's history splits from the remote's until a sync replaces it. Writing branch revisions
only by landing keeps the instance's branch a copy of the remote's history, only behind, while the push queue keeps
what's committed but not landed in the ground, where the developer builds on it.

### Continue a push past a refused landing

Land each committed changeset in the push queue that applies cleanly, skipping one the server refuses, as a merge queue
removes an entry that fails and goes on with the rest.

*Rejected because:* each committed changeset was built on the ones committed before it, so a later one can depend on a
refused one — a call to a function the refused one adds — and land without it, breaking the branch for everyone who
syncs. Commit order is the only dependency Lore knows today, so the push queue stops at a refusal; a later extension can
move a refused changeset out of the queue and go on with the rest where Lore can prove they're independent of it.

### Land a committed changeset without its conflicted files

When a landing conflicts in some files, land the rest of the changeset, and leave the conflicted files' change to land
later, once resolved.

*Rejected because:* the branch would hold part of one commit, such as a call without its definition, until the rest
lands, and everyone who syncs in between gets a branch that may not build. A commit lands as the unit the developer
committed, or not at all.

### Carry committed changesets across a sync

Keep committed changesets in the ground across a sync, carrying each onto the revision synced to by a three-way merge,
so a developer's committed work stays in the working tree whichever revision they sync to, and let a sync go ahead
before the push queue has landed.

*Rejected because:* a committed changeset that conflicts with the revision synced to has nowhere good to go. Its
conflict can't sit in the ground, which must be clean; moving the conflicted files into a changeset of their own splits
a commit, so part of it could land without the rest; and resolving it against the revision synced to adapts it to a
revision it may never land on, such as an earlier one a build machine produced artifacts for. A sync chooses a new
ground, so dropping committed changesets there, which this proposal allows only once each has landed, keeps the ground
exactly the revision the developer chose and loses nothing, as a Perforce sync to an earlier revision takes submitted
files back ([`p4 sync`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_sync.html)).

### Keep a parked changeset's locks

Leave a detached changeset's locks held while it's parked, either until their lease runs out, as for any session left
idle on its file, or renewed for as long as the changeset exists.

*Rejected because:* a lapsing lease lets a short park keep the file and a long one lose it, at a moment the developer
doesn't see, and renewing the lease for the changeset's lifetime lets parked work that nobody is editing keep everyone
else off the file indefinitely, the idle session the successor-locks LEP's lease exists to end. Detaching is the point
the developer chose to stop working on the file, so releasing there is explicit, and attaching takes the lock again
under the check any lock request gets.

### An instance-wide active changeset with no per-call override

Keep a single per-instance pointer to an *active* changeset that every new change goes to, switched by whoever needs
another, as JetBrains Rider does inside the IDE with the active changelist of the IntelliJ platform it's built on
([changelists](https://www.jetbrains.com/help/idea/managing-changelists.html)) (raised in this proposal's public
discussion).

*Rejected because:* an instance serves several callers at once — an editor, build tools, and agents working in parallel
— so switching the one pointer for one caller sends every other caller's new work into that changeset too. This proposal
keeps the instance-wide choice as the default changeset, and lets each caller override it for its own changes, so every
tool agrees on the default and no caller changes it for the others.

### One default changeset per user, shared by their instances

Give each user a single default changeset that every instance of theirs attaches, so work moves between machines without
copying.

*Rejected because:* a user often runs several instances at once — a desktop and a laptop, or several over a shared store
for parallel agents — and each commits onto its default changeset automatically, so they'd write one changeset at the
same time and diverge constantly, where single-writer use across machines has to be sequential. Instances on different
branches would also re-ground the shared changeset back and forth.

### Leave recovering a pushed changeset to v2

Ship v1 with pushed backup but no way to bring a pushed changeset onto another instance until v2 adds attaching.

*Rejected because:* v1's off-machine backup couldn't be recovered — a developer who loses a machine would see their work
on the remote with no way to get it back — while copying into the default changeset needs none of v2's overlay of
several attached changesets.

### Push changesets to servers that predate this proposal

Push a changeset to any server, as a branch is pushed today, so off-machine backup works before the server upgrades.

*Rejected because:* an older server can't refuse a push to a changeset from anyone but its creator, can't list a user's
changesets, so recovering after losing a machine would need the changeset's ID, and doesn't know to keep the grounds a
changeset's revisions record. A pushed changeset would carry different guarantees depending on the server it reached,
and since servers are expected to support changesets before the clients that push them arrive (see *Migration Plan*),
the backup it would buy before an upgrade is short-lived.

### Separate proposals for each part

Split this proposal in three, each accepted on its own: changesets with only the default changeset, committing without
syncing, and several attached changesets.

*Rejected because:* committing without syncing is how committing a changeset works on a busy branch, not a feature
beside it: without it, every changeset committed there forces a sync, which re-grounds the developer's remaining
changesets onto everyone else's changes, and changesets would leave Motivation 7 unsolved. And the three rest on one
model, `working tree = ground + Σ(attached changesets)`, and each would have to settle it. Committing without syncing
and selective sync change what the ground is, and several attached changesets change what's summed on top of it;
designed apart, each proposal would define the ground or the overlay for itself, and the invariant would hold only if
all three happened to agree. The phasing keeps the cost of one proposal down instead: v1 is implementable and useful on
its own, and v2 builds on it without changing what v1 decides.

### Require a sync before committing

Refuse to commit unless the ground is the branch's latest, as `lore commit` does today and as the first draft of this
proposal did.

*Rejected because:* on a busy branch, committing would take everyone else's changes first, every time, and re-ground the
developer's remaining changesets onto changes they haven't built, which breaks teams that sync only to revisions a build
machine produced artifacts for ([raised in this proposal's public
discussion](https://github.com/EpicGames/lore/pull/74#issuecomment-4907103547)), and on a large repository the sync can
cost far more than committing.

## Prior Art

- **Jujutsu** — the working tree is itself a revision (jj calls it the working-copy commit, [working
  copy](https://jj-vcs.github.io/jj/latest/working-copy/)), snapshotted automatically on every command, with no staging,
  and anonymous heads let many lines of work coexist. Crucially for this proposal, jj materializes **one** working-copy
  revision per directory and runs parallel streams through `jj workspace` — separate directories, its equivalent of Git
  worktrees — rather than overlaying several changes co-resident in one tree, which is exactly the gap changesets fill.
  jj also keeps conflicts as first-class objects and defers resolution
  ([conflicts](https://jj-vcs.github.io/jj/latest/conflicts/)) — the same stance changesets take, a conflict against the
  ground riding as marked state on the changeset rather than blocking the attach.
- **StGit and quilt** ([StGit](https://stacked-git.github.io/), [quilt](https://savannah.nongnu.org/projects/quilt)) —
  maintain a stack of patches on top of a revision and operate on the series as a unit (push, pop, refresh), the direct
  analog of attaching, detaching, and committing the series as a unit.
- **Mercurial** — `shelve` parks work ([shelve](https://wiki.mercurial-scm.org/ShelveExtension)), bookmarks are
  lightweight movable pointers ([bookmarks](https://wiki.mercurial-scm.org/Bookmarks)), and topics and evolve provide
  mutable, named lines of in-progress history ([evolve](https://www.mercurial-scm.org/doc/evolution/)). Mercurial calls
  a revision a *changeset*; a Lore changeset isn't a revision but a set of changes with a history of its own, applied on
  top of the branch the instance is on.
- **Git** — `stash` parks work as snapshots taken out of the working tree
  ([`git stash`](https://git-scm.com/docs/git-stash)); worktrees give parallel working trees but in separate directories
  ([`git worktree`](https://git-scm.com/docs/git-worktree)); branches are mutually exclusive in one tree. Together they
  illustrate the gap this proposal targets.
- **Sapling** — lightweight stacks of revisions and restacking them
  ([stacks](https://sapling-scm.com/docs/overview/stacks), [rebase](https://sapling-scm.com/docs/overview/rebase)),
  showing routine movement of a line of history onto a new revision.
- **Perforce pending changelists** — the closest existing model for grouping in-flight work. A *pending changelist*
  groups opened files with a description in one workspace; files start in the *default changelist* and are moved into
  numbered ones ([`p4 reopen`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_reopen.html)), and
  [`p4 shelve`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_shelve.html) stores a changelist's files
  server-side so work is backed up and other users can
  [`p4 unshelve`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_unshelve.html) it — directly parallel to the
  default changeset, organization by reassignment, and pushed changesets that others can copy. It differs on the points
  this proposal needs: a file lives in exactly one changelist (no overlay of several streams in one tree), grouping is
  file-granular (not per-hunk), a changelist has no history of its own (no per-stream backup history), and it's tied to
  the workspace rather than being a portable unit you can commit onto any branch.
- **Perforce submit from an older sync** — Perforce keeps the revision each file was synced to (its *have list*,
  [`p4 have`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_have.html)), so a submit lands at the head while
  every other file stays at the revision it was synced to, and only the submitted files move. It refuses to submit a
  file that changed at the head since it was synced until the developer resolves it
  ([`p4 submit`](https://www.perforce.com/manuals/cmdref/Content/CmdRef/p4_submit.html)), and a later sync to an earlier
  revision takes the submitted files back to that revision. Lore keeps one revision per instance rather than one per
  file, which is why committing without syncing needs a ground that holds committed changesets, and why a selective sync
  composes a ground whose changesets record which revision each file came from, as a have list does; where the
  repository opts in, it merges non-overlapping changes to a file that changed on the branch rather than requiring a
  resolve, which today's whole-file fast-forward merge doesn't; and, like a Perforce sync to an earlier revision, a sync
  leaves committed work out of the tree when the revision synced to doesn't contain it, which Lore allows only once that
  work has landed.
- **Merge queues** — GitHub's merge queue lands queued pull requests on the target branch in first-in, first-out order,
  testing each against the branch together with the pull requests ahead of it, and removes one that fails its checks or
  conflicts while the rest go on ([managing a merge
  queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)).
  An instance's push queue lands its committed changesets first in, first out the same way, but it's local to the
  instance and holds one developer's work, nothing tests an entry beyond the landing applying cleanly and the lock
  check, and a refused entry stops the queue, since each was built on the ones before it. A queue on the server that
  tests entries before landing them is an extension this design leaves room for.

Worth borrowing from elsewhere: StGit's stack-as-unit operations, Perforce's default and numbered changelists for
organizing work, `p4 shelve` for sharing it, its submit onto the newest revision without a sync, and a merge queue's
landing in order.

Worth avoiding: Git's `stash`, which takes parked work out of the tree as snapshots with no history of their own.

## Unresolved Questions

This proposal deliberately leaves these to the implementation phase, to settle by experimentation; none is a feasibility
blocker — each is a policy or default-behavior choice with a sensible starting default (for example, assign a
region-spanning edit to the changeset it most overlaps, or coalesce unpushed revisions).

- When a single edit spans regions held by different attached changesets (or a changeset region and a ground region), is
  it split at the region boundary or assigned wholesale to one changeset?
- Are a changeset's revisions visible in `lore history`, and how long does a discarded or committed changeset stay
  recoverable before the reachability collector reclaims it?
- What default commit delay keeps revision volume bounded while keeping work backed up, when does Lore coalesce a
  changeset's revisions it hasn't pushed yet, and does automatic committing also need a longest wait after the first
  mark, so marks that never pause still get committed?
- Can a developer obliterate a pushed changeset's content at once, for content that must not stay on the server until
  the reachability collector reclaims it?
