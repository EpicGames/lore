---
lep: 2026-12-15-choose-the-default-branch-at-creation
title: Choose the default branch at creation
authors:
  - tanweijian
status: Draft
created: 2026-12-15
updated: 2026-12-16
---

# Choose the default branch at creation

## Summary

This proposal adds `--default-branch <name>` to `lore repository create` for local [repositories](../glossary.md#repository) and repositories on a [remote](../glossary.md#remote). The first [instance](../glossary.md#repository-instance) starts on the [branch](../glossary.md#branch) you choose. For a remote repository, a plain `lore clone` starts on that branch too. Omitting the option keeps `main`.

## Motivation

A team whose builds expect `develop` needs new instances to start on that branch. Today the [create command](../../lore-revision/src/repository/create.rs) always chooses [`main`](../../lore-revision/src/branch.rs#L493). Creating `develop` afterward leaves `main` as the repository default. Each developer and build script must remember to [specify the branch when cloning](../../lore-revision/src/repository/clone.rs).

## Goals / non-goals

### Goals

- Choose the default branch for one repository through the [CLI](../glossary.md#cli) or library.
- Keep the initial instance, the remote and plain `lore clone` on the same default branch.
- Preserve the default for existing scripts.

### Non-goals

- Change the default branch of an existing repository.
- Set a preference across repositories.

## Proposed design

To start on `develop`, run one of these commands in the directory for the new instance. The first creates a local repository. The second creates one on a remote.

```sh
lore --offline repository create my-project --default-branch develop
lore repository create lore://127.0.0.1:41337/my-project --default-branch develop
```

The option also works with `--local`. In both examples, Lore creates only `develop` and makes it current. Creation adds no [revision](../glossary.md#revision). Both repositories record the branch name and [ID](../glossary.md#branch-id). In the remote example, running `lore clone lore://127.0.0.1:41337/my-project` in another directory also selects `develop`.

C callers choose the branch through `default_branch_name` in the repository creation arguments. Callers that leave the field empty get `main`.

The CLI rejects an explicit empty name. The [branch naming rules](../../lore-revision/src/branch.rs) exclude names over 1,000 UTF-8 bytes and names that parse as a nonzero branch ID. Lore checks the name even on a dry run. Invalid names leave the remote and any existing instance untouched, including with `--force`.

Retry a remote create with the original repository ID, repository name and branch name. If the [server returns an existing record](../../lore-server/src/grpc/repository/v1/repository_create.rs#L262-L278), the client uses its branch ID only when the default branch name matches exactly. The client fails the call if the name differs or the ID is missing, malformed or zero.

In a [shared store](../glossary.md#shared-store), the same repository ID must keep its repository name and default branch name. An offline retry reuses the stored branch ID. An online retry fails if the remote and shared store disagree on the branch ID, even when the names match.

If the remote or shared store rejects the request, or the client detects a conflicting default, Lore leaves the existing instance in place even with `--force`. A local failure can occur after the remote has created the repository. In that case, the remote keeps its default.

## Compatibility

- **Wire format** — The remote wire format stays the same. The local [service process](../glossary.md#service-process) receives an extra string in the create arguments. Earlier and newer builds reject each other's messages with `ServiceUnavailable` during the [schema handshake](../developing/decisions/00025-service-version-compatibility.md).
- **Client/server protocols** — Both client versions use the existing [v1 RepositoryCreate request and response](../../lore-proto/proto/lore/repository/v1/repository.proto). Both server versions accept `default_branch_id` and `default_branch_name` and [return them](../../lore-server/src/grpc/repository/v1/record.rs). Authentication stays the same. An [older client](../../lore-revision/src/repository/create.rs) ignores the returned default on a retry and can start its instance on `main` even when the remote uses `develop`.
- **Retries** — The [RPC contract](../../lore-proto/proto/lore/repository/v1/repository.proto#L13-L18) guarantees success on replay only for an identical request. The current server can also return a record when just the repository name and ID match. A server that enforces the stricter rule can reject a different branch ID with `ALREADY_EXISTS`. The client reports the failure and creates no instance.
- **Interrupted creation** — If a previous attempt stored only the branch, both the [v1 handler](../../lore-server/src/grpc/repository/v1/repository_create.rs) and the [legacy handler](../../lore-server/src/grpc/handlers/repository_create.rs) must verify the existing branch ID and exact name before accepting a collision. A mismatch returns `ALREADY_EXISTS`. Older servers can accept a conflicting ID in this case.
- **On-disk format** — Both versions read and write the existing [repository metadata](../../lore-revision/src/repository.rs) keys `default-branch` and `default-branch-name`.
- **CLI and public API** — `--default-branch <name>` is optional. An empty CLI value exits with usage code 2. Other invalid names and a default that conflicts with published repository metadata return `InvalidArguments` ([3](../../lore-capi/lore.h#L230)). A forced replacement that would remove the selected shared store also returns `InvalidArguments`. If the instance ID has the wrong length or changes while creation waits, `--force` returns `RepositoryAlreadyExists` ([58](../../lore-capi/lore.h#L298)). The create event stays the same.
- **C API** — Both `lore_repository_create` and `lore_repository_create_async` read `default_branch_name` at the end of [`lore_repository_create_args_t`](../../lore-capi/lore.h). An empty or zero-initialized field selects `main`. The larger structure breaks binary compatibility with existing C callers.
- **Rust callers** — Set `default_branch_name` in [`LoreRepositoryCreateArgs`](../../lore/src/repository.rs) to the branch name or `Default::default()` for `main`. Callers of the lower-level `lore_revision::repository::create::CreateOptions` add `default_branch_name: None` to keep `main`.
- **Rust transport** — `lore_transport::traits::Repository::create` and the gRPC client return the recorded branch ID and name in place of `RepositoryData`. Implementations and direct callers must update their return types.

## Non-functional considerations

- **Concurrency** — The remote decides which create claims a repository name and which metadata wins for one ID. Two simultaneous requests with different branch names can both create branches before the [metadata claim](../../lore-server/src/grpc/repository/v1/repository_create.rs). Only one becomes the default. In a shared store, the first create to claim the metadata sets the default.
- **Memory** — The name takes at most 1,000 bytes of text per valid call, independent of repository size.
- **Statelessness** — The choice belongs to one repository. No process setting carries it over to later calls.
- **Determinism** — Lore keeps the established ID for `main`. Local and remote creation derive the ID from the exact name. A retry proposes the same ID even if the server stored only the branch. The client uses the ID the remote returns.

## Migration plan

1. **Before upgrade**, update Lore Server first if callers need to retry interrupted creates with a possible branch collision. Fresh creates work with either server version. Rebuild applications and bindings that call either C create function against the new header. Initialize `default_branch_name` even when choosing `main`. The library receives a pointer without a size. Reading the added field from an old caller's shorter structure can read past its end.
2. **At upgrade**, deploy those callers and the library together. An old library ignores the new field and creates `main` even when the caller requests another branch. When using the local service, update it with the CLI. If the handshake reports `ServiceUnavailable` for a schema mismatch, run `lore service stop` and restart with the matching build.
3. **Rollback** — If any caller still uses the old argument layout, stop create calls and restore the previous C callers and library together. Restore the previous CLI and service together and omit the option. Both versions can open repositories with a custom default. With an older client, use `lore clone` for an existing remote repository. Avoid repeating `repository create --id`, including offline, where older clients can overwrite the shared store's default with `main`. The remote and stored data need no migration.

## Security considerations

The existing create permissions and branch name checks apply. Lore treats the name as [metadata](../glossary.md#metadata). A name such as `team/develop` grants no additional access and creates no directory. The client rejects a remote response that names a different branch.

## Privacy considerations

Readers can see the chosen name in [`lore repository info`](../../lore-revision/src/repository/info.rs). It has the same visibility and retention as other default branch names.

## Risks and assumptions

**Assumptions**

- **Assumption:** A remote returns the recorded branch ID and name on create. *Invalidated if:* a server omits either field or echoes a conflicting request on retry.

**Risks**

- **Risk:** Reusing an explicit repository ID with different branch names during concurrent or interrupted creates can leave an extra branch on a remote. *Mitigation:* generate a fresh repository ID for each project and repeat the original arguments on retry.

- **Risk:** A script that switches to `main` by name fails on a repository that starts on `develop`. *Mitigation:* omit the option for that script or read the default from `lore repository info`.

## Drawbacks

- C applications that create repositories must rebuild even if they keep `main`.

## Alternatives considered

### Add separate C functions for a named branch

*Rejected because:* preserving the old structure this way would add two public entry points and a second argument type for one optional field. Extending the existing structure keeps one pair of functions at the cost of a coordinated rebuild.

### Create a second branch

*Rejected because:* a second branch leaves the default unchanged for everyone who clones without naming a branch.

### Set a machine-wide default

*Rejected because:* the same creation script could choose different branches on two machines, and a team couldn't specify its choice per invocation.

## Prior art

[Git's init command](https://git-scm.com/docs/git-init) takes `--initial-branch` for one invocation. Lore calls the option `--default-branch` because the choice also determines which branch a later instance takes when cloning.

## Unresolved questions

None.
