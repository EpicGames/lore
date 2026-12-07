---
type: breaking
---

- `lore-capi`: `lore_filter_exclude_event_data_t` gains a field after its existing ones, so the struct is larger. The
  field is `type`, a `lore_node_type_t`, the kind of the path the filter left out: a file, a directory or a link, in
  the same form as `lore_repository_status_file_event_data_t` reports it. Every command that sends the event fills it.
  A path whose kind Lore doesn't read is reported as a directory, such as one that neither the working tree nor the
  tree holds, an untracked one a lock command names, or an untracked one named below a directory the filter leaves
  out, which Lore leaves out unread: with `build/` ignored, `lore status --scan build/out.o` reports `build/out.o` as
  a directory even where it is a file. Rebuild a program that reads the event against the new `lore.h`, and run it
  with a library of this release or later: an earlier library doesn't set the field.
- `lore`: A client and a running Lore service from either side of this release refuse each other's calls, since the
  events they exchange differ. Stop a running Lore service with `lore service stop` after upgrading.
- `lore-client`: with `--json`, each `filterExclude` event carries `type`, `file`, `directory` or `link`, as the C
  field above reports it.
