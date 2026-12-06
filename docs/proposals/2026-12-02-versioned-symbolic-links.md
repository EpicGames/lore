---
lep: 2026-12-02-versioned-symbolic-links
title: Version symbolic links in Lore revisions
authors:
  - Alessio Attilio
status: Superseded by the accepted LEP `2026-11-11-versioned-symbolic-links` (public as PR #305)
created: 2026-12-02
updated: 2026-12-02
discussion: https://github.com/EpicGames/lore/issues/291
---

# Version symbolic links in Lore revisions

> Superseded: the accepted design is the LEP `2026-11-11-versioned-symbolic-links` (PR #305).
> This draft's state format change, second mode bit and junction-based Windows directory links
> are not part of it: the state and node block formats stay unchanged, one mode bit marks a
> link, and Lore writes no junctions.

## Summary

Lore revisions should preserve file and directory symbolic links as links. A repository instance should recreate each link when it checks out a revision, while Lore validates that staged targets stay inside the repository and records enough information to recreate the link even when its target is absent from a later checkout.

## Motivation

Lore currently loses symbolic links when it records a working tree. A clone therefore cannot reproduce links used by frameworks, shared libraries, toolchains, datasets, and other repository content. Staging a link can also record the file it points to instead of the link itself. This makes changes hard to review and can break projects that rely on link semantics. Issue [#291](https://github.com/EpicGames/lore/issues/291) describes these cases and the existing behavior.

## Goals / Non-Goals

### Goals

- Record a symbolic link as a distinct file kind, with its target text and whether the target is a directory.
- Recreate file and directory symbolic links when Lore materializes a revision.
- Refuse staged links whose resolved targets leave the repository or enter Lore's internal `.lore/` directory.
- Keep the target text in the repository's content-addressed history and make link changes visible to status, diff, and merge operations.
- Make clients that cannot interpret the link representation refuse the new State format.

### Non-Goals

- Allow committed symbolic links to resolve outside the repository that owns them.
- Change the syntax of Lore commands or add a server RPC for symbolic links.
- Make a file system that cannot create symbolic links silently materialize the target as an ordinary file.

## Proposed Design

Treat a symbolic link as a distinct node in a revision. The node records that it is a link and whether its target was a directory when staged. Its content holds the target path. Staging resolves the target against the repository tree, checks the resolved path, and records the target using the repository's spelling. A staged target must exist and must stay within the owning repository; this includes links in a linked repository, which cannot point into the repository that mounted it. The check rejects paths into `.lore/` and paths that escape through a chain of links.

When Lore checks out a revision, it recreates the recorded link rather than writing the target text as file contents. The recorded target kind lets a checkout recreate a directory link even when a view filter excludes the target or a later revision removes it. A file system that cannot create the required link type reports that limitation instead of changing the link into a regular file. On Windows, directory links use the platform representation needed to materialize them; Lore continues to report and stage the repository-relative target.

The link kind and target kind participate in the State's mode and format checks. Existing state formats remain readable. A new State format identifies revisions with symbolic links, so a client that predates the representation refuses the revision before treating its target text as an ordinary file. The target itself remains content-addressed like other file content.

## Compatibility

- **Wire format** — No RPC or storage wire fields change. Peers transfer the new State and target content through the existing content-addressed storage paths.
- **Client/server protocols** — No RPC shape changes. A new client can read older revisions. A client limited to earlier State formats refuses a revision written with symbolic-link support.
- **On-disk format** — State format 4 represents symbolic-link nodes. Transient States that also carry link-merge metadata use format 5. Mode bit `0x2000` marks a symbolic link; `0x1000` records that its target was a directory. Older clients reject these formats. A downgrade does not convert revisions already written in the new formats; clients must be upgraded before they read or check out such revisions. See [ADR-00048](../developing/decisions/00048-committed-symbolic-links-use-node-mode-and-state-format.md).
- **CLI and public API** — Command syntax stays the same, but stage, status, diff, clone, sync, switch, and reset now preserve symbolic-link behavior. The C header exposes `NodeFileMode_SYMBOLIC_LINK` and `NodeFileMode_SYMBOLIC_LINK_DIRECTORY`; callers must treat those bits as Lore-owned mode bits.

## Non-Functional Considerations

- **Concurrency** — Link validation and realization use the same staged State and checkout ordering as other file kinds. The design adds no independent background work.
- **Memory** — Lore stores the target text as the link node's content. It does not read the target file's contents to represent the link.
- **Statelessness** — The link kind and target kind live in revision data. Recreating a link does not depend on process-local state.
- **Determinism** — The State records the target path and target kind explicitly. A later checkout does not infer either from whatever happens to exist at the target path.

## Migration Plan

Existing repositories and State formats remain readable by the new client. Revisions containing symbolic links use formats that old clients refuse, so clients must be upgraded before they sync or check out those revisions. A rollback to an older client does not make the new State readable; users must keep using a compatible client or avoid writing revisions that contain symbolic links. No rewrite of existing repository data is required.

## Security Considerations

Staging refuses targets that resolve outside the owning repository or enter `.lore/`, including paths that escape through another link. This prevents a committed link from redirecting checkout or later file operations to private files outside the repository or Lore's internal data. Checkout validates the stored target again and skips unsafe links rather than following them.

## Privacy Considerations

The target path becomes repository content and is shared with peers that can read the revision, just like other file names and contents. The feature adds no user identifier or telemetry field. Contributors should not commit a link target whose path reveals information they do not intend to share with repository readers.

## Risks and Assumptions

**Assumptions**

- **Assumption:** Repository users need the link itself preserved across clones and revisions — *invalidated if:* users only need the target's bytes and never rely on link identity or relative paths.
- **Assumption:** A symbolic link should resolve within the repository that owns it — *invalidated if:* a supported workflow requires committed links to reach an external path.

**Risks**

- **Risk:** Older clients cannot read revisions using State formats 4 or 5 — *mitigation:* the format check refuses them before interpreting the node, and the release note requires users to upgrade clients before syncing or checking out such revisions.
- **Risk:** A platform or file system cannot create a link required by a checkout — *mitigation:* preflight checks the required capability and reports the failure instead of writing target text as a regular file.
- **Risk:** Platform-specific directory links can store an absolute host path — *mitigation:* Lore validates and reports the repository-relative target from State, and rewrites the host representation when it realizes the revision.

## Drawbacks

- New revisions that contain symbolic links raise the minimum client version that can read those revisions.
- A checkout depends on the host file system's ability to create the requested link type.
- Windows directory links need platform-specific realization and path handling.

## Alternatives Considered

### Copy the target into each link path

This keeps checkout compatible with clients that only know regular files, but it duplicates content and loses the link's identity and target text.

*Rejected because:* tools that expect a link, such as framework and shared-library loaders, need link semantics, and copies can diverge from their source.

### Infer a link from its target text or current file system

The node could remain a regular file and Lore could guess that its contents name a target.

*Rejected because:* ordinary text files can contain path-like content, and checkout may not have the target present from which to infer its kind.

### Add fields to every serialized node record

The node record could store link kind and target kind in separate fields.

*Rejected because:* this changes the node record layout. Storing the flags in mode and advancing the State format keeps existing node records unambiguous and lets old clients refuse the new representation.

## Prior Art

Omitted: another version control system's checkout behavior does not determine Lore's State format or its compatibility contract. The design follows Lore's own content-addressed State and platform realization requirements.

## Unresolved Questions

- Maintainers must accept this proposal before merging the implementation, including its State-format compatibility floor and reserved mode bits.
