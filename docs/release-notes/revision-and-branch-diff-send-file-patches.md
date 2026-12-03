---
type: breaking
---

- `lore-capi`: `lore_revision_diff_args_t` and `lore_branch_diff_args_t` gain `file_diff`, `context_lines`,
  `ignore_whitespace_eol` and `ignore_whitespace_inline`. With `file_diff` set, the `LORE_EVENT_FILE_DIFF` event of
  each listed file that has a patch follows its `LORE_EVENT_REVISION_DIFF_FILE`, `LORE_EVENT_BRANCH_DIFF_CHANGE`
  or `LORE_EVENT_BRANCH_DIFF_CONFLICT` event, carrying the patch `lore_file_diff` gives for the file. A branch diff's
  patch is the three-way patch from the target branch's latest to the source branch's, its conflict labels naming the
  branch diff's sides; with `auto_resolve`, a conflict it resolves carries the patch of a resolved change. The other
  three fields mean what they mean in `lore_file_diff_args_t`. The structs grow by the fields: a caller compiled
  against an earlier `lore.h`, and each language binding, rebuilds against the new layout. A zeroed struct sends no
  patches, as before.
- `lore-client`: `lore revision diff` and `lore branch diff` take `--file-diff`, which prints the patch of each listed
  file that has one as `lore file diff` prints it, and the display flags of `lore file diff`: `-U`/`--context`,
  `--ignore-space-at-eol` and `--ignore-space-change`, accepted only with `--file-diff`. `lore branch diff
  --file-diff` pages its output as `lore revision diff` does.
- `lore-revision`: Fixed `lore file diff --diff3` failing on a file the `--target` revision moves and both revisions
  change, and on a file only the `--source` revision adds or moves. The first gets the patch of its merge, the second
  no patch, since merging leaves it as it is.
- `lore-revision`: `lore file diff`, `lore file audit` and the patches of `--file-diff` read only the start of a large
  binary file in a revision, rather than all of it.
- `lore-revision`: Fixed merges treating some text files holding four-byte characters, such as emoji, as binary.
  Diffs, and merges of small files, treat a file ending in one or two bytes that start no character as binary, as
  they treat other content that is not UTF-8.
- `lore-revision`: Fixed `lore file diff` reporting a file whose lookup in a revision failed, for example offline or on
  a cancel, as missing, which made `--diff3` compare the file against an empty side. The diff now fails with the
  lookup's error.
