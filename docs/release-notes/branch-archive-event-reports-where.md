---
type: breaking
---

- `lore-capi`: `lore_branch_archive_event_data_t` gains two fields after `name`, so the struct is larger. `local` is set
  where the archive changes the branch's names in the local store. `remote` is set where the remote accepted the
  archive, or on a dry run where the remote holds the branch live. `lore_branch_archive` sends the event after it has
  tried the remote. A dry run whose remote can't answer sends no event. Rebuild a program that reads the event against
  the new `lore.h`. The rebuilt program needs a library of this release or later, since an earlier library doesn't set
  the two fields. A client and a service exchange the event, so upgrade them together.
- `lore-client`: With `--json`, the `branchArchive` event of `lore branch archive` and `lore branch create --force`
  carries `local` and `remote` beside `name`.
