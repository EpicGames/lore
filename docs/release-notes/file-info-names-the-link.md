---
type: breaking
---

- `lore-capi`: `lore_file_info_event_data_t` gains `link_path`, `link_repository` and
  `link_revision` after its existing fields: the mount of the innermost link a path inside a link,
  or a link mount, comes from, the repository it links and the revision it pins, empty and zero
  outside a link. A program that reads the event rebuilds against the new `lore.h`, and a client
  and a service exchange it, so upgrade them together.
- `lore-client`: `lore file info` prints the link as a `Linked from:` line, and `--json` carries
  it as `linkPath`, `linkRepository` and `linkRevision`, left out outside a link.
