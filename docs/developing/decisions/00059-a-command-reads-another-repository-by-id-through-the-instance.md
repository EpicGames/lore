---
status: accepted
date: 2026-12-04
---

# ADR-00059: A command reads another repository by ID through the instance it runs in

## Context and Problem Statement

`lore revision info` read only the repository of the instance it ran in, so `lore file audit` couldn't read who made the revisions of a file in a linked repository, and printed `unresolved` for them. [Per-line attribution for files](../../proposals/2026-09-23-per-line-attribution-audit-api.md) sets out the problem and the design. This record states the pattern the change sets for any later command that reads a repository other than the instance's.

How should a command that runs in an instance read a revision of another repository?

## Decision Drivers

- Most commands depend on the instance's working tree, current branch or staged changes, so a repository other than the instance's means nothing to them.
- The remote decides who can read a repository, with one token per repository ([ADR-00003](00003-auth-tokens-for-sub-repos.md)).
- A read the local store serves should not wait for the remote.
- A caller names a repository as the C API names it elsewhere.

## Considered Options

- A repository ID argument on each command that can read another repository.
- A repository ID among the global arguments, for every command.
- An argument that names a link by its mount path.
- The revision graph API, which takes a repository ID with no instance.

## Decision Outcome

Chosen option: "A repository ID argument on each command that can read another repository", because only commands that read stored history have a meaning for another repository, and an argument of their own can't reach a command that depends on the instance.

A command that takes the argument follows these rules:

- **Type.** The C API takes the ID as a `lore_partition_t` named `repository`, where zero names the instance's repository. The CLI takes it as `--repository-id <id>`, since the global `--repository` names the instance's path, and refuses text that isn't a whole hex ID, or is the zero ID.
- **Context.** The command reads through the instance: its stores, its remote and its credentials. The other repository's context connects at its first use (`RepositoryContext::to_mounted_context_on_first_use`), so a read the local store serves doesn't wait for the remote. `repository::read_target` in `lore-revision` builds it.
- **No link check.** The ID isn't checked against the instance's links. The remote authorizes a read it serves.
- **The instance's own ID** reads as no ID.
- **A revision that names no branch.** Another repository has no current revision or branch in the instance, so a revision that names no branch, or no revision, is taken on that repository's default branch. The command reads the default branch only then (`revision::ImpliedBranch::Default`).

### Consequences

- Good, because the commands that depend on the instance are untouched, and gain no exceptions.
- Good, because a read in another repository of a whole hash, or of a revision that names its branch, costs nothing more than a read in the instance's own repository when the local store holds it. A revision that names no branch also reads the repository's default branch.
- Good, because the argument has the type the revision graph API and the audit range use, so a caller passes a range's repository as it is.
- Bad, because each command that needs the argument adds it, and its help, on its own.
- Bad, because a read the local or shared store serves isn't authorized, as for any read by hash in a client's store, so a store holds only what all its users may read.
- Bad, because each read in another repository that needs the remote opens a connection of its own, since a linked repository's connections aren't reused.

## Pros and Cons of the Options

### A repository ID among the global arguments, for every command

- Good, because every command takes the ID the same way.
- Bad, because commands that write, or read the working tree or the current branch, would each need to refuse it, or act on the wrong repository without an error. The revision graph proposal rejects an instance-free mode of the branch verbs for the same reason ([2026-10-23-low-level-revision-graph-api](../../proposals/2026-10-23-low-level-revision-graph-api.md)).

### An argument that names a link by its mount path

- Good, because it matches `lore link info`, and the link supplies the branch it follows.
- Bad, because an audit range names a repository, not a mount path, and a repository the instance doesn't link has no mount path.

### The revision graph API

- Good, because it already takes a repository ID with no instance.
- Bad, because it has no verb that reads a revision's metadata, and a command running in an instance already has the stores and credentials it needs.
