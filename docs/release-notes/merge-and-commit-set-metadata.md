---
type: breaking
---

- `lore-client`: `lore branch merge`, `lore branch merge start`, `lore branch merge into` and `lore commit` take
  `--metadata <key>=<value>`, repeatable, which sets a string metadata entry on the revision the command creates. The
  value starts after the first `=`. An entry for the key `branch` is refused with exit status 3 before the command
  changes anything. Any other entry replaces the value `--inherit-metadata` carries and the value the command writes
  under the same key, `merged-by` included, and `committed-by` for `lore commit` and `lore branch merge into`. `lore
  branch merge` and `lore branch merge start` set the entries when they stage the merge, and the commit of the merge
  then writes its own keys, such as `message` and `committed-by`, over them. A merge without `--link` that stops on
  conflicts or runs with `--no-commit` keeps the entries, and the `lore commit` that follows records them. A merge or
  commit that creates revisions in linked repositories, and a commit that creates revisions in layers, sets the entries
  on each of them. A merge of one link with `--link` that commits on its own also sets them on the instance's own
  revision. After a merge with `--link` stops on a conflict or runs with `--no-commit`, the `lore commit` of the whole
  instance that finishes it records the entries, on the instance's own revision and on the linked revision, only when
  given them as `--metadata`, and `lore branch merge abort --link` leaves none of them behind. A whole merge resumed
  with `lore branch merge start` after a conflict in a linked repository sets the entries that call is given. With
  entries or `--inherit-metadata`, a merge start whose metadata would exceed the 1 MiB metadata limit on any revision it
  stages, with the keys `--inherit-metadata` carries and the entries, or, without `--no-commit`, on what the commit of
  the merge records with the keys that commit writes, fails with exit status 118 (`LORE_ERROR_CODE_OVERSIZED`) before it
  changes the working tree or the staged state. A merge into whose metadata would exceed the limit on any revision it
  commits fails the same way before it commits any.
- `lore-capi`: `lore_branch_merge_start_args_t`, `lore_branch_merge_into_args_t` and `lore_revision_commit_args_t` gain
  `metadata_keys`, `metadata_values` and `metadata_formats` after their existing fields, so each struct is larger. The
  key, value and format at each index form one entry; empty arrays set nothing. A call whose three arrays differ in
  length, that sets the key `branch`, or that names `LORE_METADATA_TYPE_BINARY`, fails with
  `LORE_ERROR_CODE_INVALID_ARGUMENTS` before it changes anything, and so does a value that doesn't parse as its format.
  A Boolean value is `true`, `1`, `yes` or `on`, or `false`, `0`, `no` or `off`, in any case, as
  `lore_revision_metadata_set` reads it. A program built against an earlier `lore.h` passes a smaller struct, which the
  library reads past, so nothing reports the mismatch at run time. Rebuild a program that calls
  `lore_branch_merge_start`, `lore_branch_merge_into`, `lore_revision_commit` or their `_async` forms against the new
  `lore.h`, and set the new fields or zero them. A client and a service refuse each other when only one of them is from
  this release, so upgrade them together, and stop a running Lore service with `lore service stop` after upgrading.
- `lore-client`, `lore-capi`: `lore branch merge into` and `lore_branch_merge_into` refuse a target branch whose latest
  revision the current branch has not merged with `LORE_ERROR_CODE_BRANCH_ADVANCED`, exit status 41, in place of an
  internal error, so a caller can tell this refusal apart from other failures without reading the message. Other
  failures of that check keep their own error code. Merge the target branch into the current branch, then merge into it
  again.
- `lore`: `revision::commit_with_metadata` checks its keys, values and formats as the C API calls above do, and refuses
  them as `InvalidArguments`. It refuses an entry for the key `branch`, which it wrote over the branch the revision
  records, and a Boolean value other than `true`, `1`, `yes`, `on`, `false`, `0`, `no` or `off`, which it read as false
  before, and reads `yes` and `on` as true.
