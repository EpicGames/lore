---
status: accepted
date: 2026-12-01
---

# ADR-00048: Committed symbolic links use node mode and a new state format

## Context and Problem Statement

Issue [#291](https://github.com/EpicGames/lore/issues/291) adds symbolic links as a distinct kind of file in a revision. A node must retain both that it is a link and whether its target was a directory, including when a checkout no longer has the target. Clients predating this representation must refuse revisions containing it rather than materialize the link target as regular file content.

## Decision Drivers

- The link kind and target kind must travel with the node through revisions and merges.
- Existing serialized nodes must remain unambiguous.
- Older clients must reject revisions using symbolic links.
- The link's target text remains its immutable content.

## Considered Options

- Store link kind and target kind in node mode and advance the state format.
- Add node fields and migrate the node record layout.
- Infer link kind from content or filesystem state.

## Decision Outcome

Chosen option: "Store link kind and target kind in node mode and advance the state format". Mode bit `0x2000` marks a symbolic link; bit `0x1000` marks that its target is a directory. The state format advances to 4, which clients limited to earlier formats reject. Transient states carrying both link-merge metadata and symbolic links use format 5 so clients that understand the older merge format still refuse the new node encoding. The target text is stored in the immutable content addressed by the node.

ADR-00047 is superseded. Bits `0x1000`, `0x2000`, `0x4000`, and `0x8000` are reserved for Lore; the revision tree API exposes and accepts none of them as caller mode bits.

### Consequences

- Good, because checkout can create a directory link even when its target is absent.
- Good, because an older client refuses the state before interpreting the node as an ordinary file.
- Bad, because state format 4 and two additional reserved mode bits reduce compatibility with older clients and callers using those bits.

## More Information

This decision supersedes [ADR-00047](00047-a-node-mode-holds-lore-flags-in-its-top-bits.md). The representation is implemented in `lore-revision/src/state/block.rs` and `lore-revision/src/state.rs`.
