---
status: accepted
date: 2026-12-01
updated: 2026-12-05
---

# ADR-00048: Committed symbolic links use one node mode bit, with no state format change

## Context and Problem Statement

Issue [#291](https://github.com/EpicGames/lore/issues/291) adds symbolic links as a distinct kind of file in a revision. A node must record that it is a link, its target text stays its immutable content, and clients predating the representation must read the node as a small text file rather than refuse the revision. This ADR aligns the implementation with the accepted proposal for versioned symbolic links (LEP `2026-11-11-versioned-symbolic-links`, public as PR #305), which requires the state and node block formats to stay unchanged and a single mode bit to mark a link.

## Decision Drivers

- The encoding can't be changed once revisions are pushed, so the state and node block formats stay as they are.
- One mode bit marks a link; whether it is written as a directory or a file link is decided from what its target resolves to at the time of writing, so no second bit records the target's kind.
- Target text is validated lexically at stage, commit, push and before every write, and resolved against the revision's tree, never by following the disk.

## Considered Options

- One reserved mode bit (`0x2000`) for the link flag, no format change, lexical validation and tree resolution (the accepted LEP).
- Two mode bits (`0x2000` link, `0x1000` target-is-directory) plus a new state format (formats 4 and 5) so older clients refuse link-carrying revisions — the earlier draft of this ADR.

## Decision Outcome

Chosen option: one reserved mode bit, no format change. Mode bit `0x2000` (`NodeFileMode::SYMBOLIC_LINK`) marks a symbolic link node; its content is the link's relative target text, stored as an ordinary fragment so an older client reads it as a small text file. The state format does not advance: `StateFormat` keeps its existing versions. The target's kind is not stored; it is resolved against the tree when the link is written. Target text is valid only when it is relative, `/`-separated, every `..` ahead of every name, no more `..` than the link's depth, and every name one a node may carry on every platform; text that breaks a rule is refused at stage, commit, push and before every write, and resolution never follows the disk.

The earlier draft of this ADR (two mode bits and state formats 4 and 5) is rejected: it would make every older client refuse every new revision, and bit `0x1000` belongs to callers of the revision tree API. ADR-00047 stands as accepted; nothing supersedes it.

### Consequences

- Good, because older clients and servers read and carry link nodes without refusing them, as ordinary small files.
- Good, because a change of type is part of a node's identity: comparisons treat a flag change at the same content as a change.
- Bad, because an older client converts a link node to a regular file whenever it commits a change that stages it; the release notes say so.

## More Information

The representation is implemented in `lore-revision/src/state/block.rs` (the mode bit), `lore-revision/src/util/symlink.rs` (lexical validation and tree resolution), and the state format in `lore-revision/src/state.rs` is unchanged.
