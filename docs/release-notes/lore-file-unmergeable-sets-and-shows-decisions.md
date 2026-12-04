---
type: feature
---

- `lore-client`: `lore file unmergeable set|clear|auto <paths>...` gives each file an unmergeability decision of its
  own: `set` makes it unmergeable and `clear` mergeable, whatever the repository's `unmergeable` extension list says,
  and `auto` removes the file's decision so the list decides. A directory stands for every file below it, except the
  files below a link's mount, and a file whose decision already is the one asked for is left as it is. Nothing on disk
  changes. Each file is printed with the state the command leaves it in, as `show` prints it. These commands and
  `show` take their paths from a targets file with `--targets`, and report each file as the repository spells its
  path.
- `lore-client`: each of these stages the files as any staged file is staged. The next commit records the decision as
  a modify of the file, even where nothing else changed, with what the working tree holds then, a deletion included,
  so edits not staged yet go into that commit too. That commit reads every file staged, one whose content is unchanged
  included.
- `lore-client`: files the view leaves out are reached only with `--force`, as a forced stage reaches them, so a plain
  `lore unstage` takes back every decision a plain call stages. A path outside the repository, one the staged revision
  doesn't hold, a deleted one, a file that isn't tracked, a link, its mount or a path inside it, and, without
  `--force`, a path the view leaves out fail with `InvalidArguments` (3), and nothing is staged. No push, lock or merge
  is gated on a decision.
- `lore-client`: `lore file unmergeable show <paths>...` prints whether each file is unmergeable and what decided it:
  the file's own decision, the extension list, or neither, for every file the paths name, the view or not. It reads the
  list from the remote, or from the local store with `--local` or `--offline` and where the remote can't be reached,
  and says so for a file left on auto where the list can't be read. A value of the `unmergeable` key that isn't text
  reads as an empty list, as the server reads it.
- `lore-revision`: committing keeps the committed content of a file the view leaves out, with no file in the working
  tree at its path, where only decisions are staged for it, rather than recording it deleted. A file a forced stage
  stages there, its content changed or not, is read from the working tree and recorded deleted where the working tree
  holds none, except a file committed empty that the stage took empty, which keeps its committed content. A file
  committed empty, then staged with content and emptied again before committing, records no change, where the commit
  recorded it as modified.
- `lore`: the C API gains `lore_file_unmergeable_set` and `lore_file_unmergeable_show`, with their `_async` forms.
  Both send `LORE_EVENT_FILE_UNMERGEABLE` for each file, with `unmergeable` and a `lore_unmergeable_source_t` naming
  what decided it, `LORE_UNMERGEABLE_SOURCE_LIST_UNAVAILABLE` where the list can't be read.
  `lore_file_unmergeable_set` takes a `lore_unmergeable_decision_t` and reports the state it leaves each file in.
