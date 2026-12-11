---
type: breaking
---

- `lore-revision`: `lore link list` reads each pinned revision of a linked repository once, and the
  linked repositories concurrently. With 69 links to 17 repositories it takes 2.5 s rather than
  20 s, and 2.6 s rather than 10 s with `--json`.
- `lore-client`: With `--json`, the `linkEntry` events of `lore link list` and the `entry` of
  `lore link info`'s `linkInfo` event carry `branchName`, the name of the branch in the linked
  repository, empty where it can't be read.
- `lore-capi`: `lore_link_entry_event_data_t` gains `branch_name`, a `lore_string_t`, after its
  existing fields, so the struct is larger, and the later members of
  `lore_link_info_event_data_t`, which embeds it, move. Rebuild a program that reads either event
  against the new `lore.h`: a program built against the earlier `lore.h` reads the members of
  `lore_link_info_event_data_t` after `entry` at offsets that no longer hold them. The rebuilt
  program needs a library of this release or later, since an earlier library doesn't set the
  field. A client and a service exchange the events, so upgrade them together.
