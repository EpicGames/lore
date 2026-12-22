---
type: fix
---

- `lore-revision`: Fixed `lore file reset --last-merged-from` and `lore_file_reset_to_last_merged`
  resetting files and clearing their dirty marks before they refused a link staged for a change of
  its own, such as a change of its pin, at or below the paths they reset, and a dry run of them
  reporting success over such a link. They refuse such a link that the view keeps before they
  change any file or dirty mark, in a dry run too. That includes a link staged as added that the
  last merge lacks, with or without `--purge`. A reset without `--purge` left such a link in place
  while it reset the files around it.
