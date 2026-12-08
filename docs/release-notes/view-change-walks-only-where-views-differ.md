---
type: improvement
---

- `lore-revision`: `lore sync --view` and the other walks comparing two revisions under two views
  with the same ignore rules skip a directory whose content is unchanged where the two views give
  everything below it the same verdicts, so a view change of one line reads only the part of the
  tree that line reaches. Removing one exclusion from a 3,741-rule view of a large repository took
  the delta from about 9 minutes to under a second. The changes found are the same, and no
  `FilterExclude` event is sent for the paths below a skipped directory.
- `lore-revision`: a view or ignore file holding many rules such as `/a/**/b/content` tries each of
  them only for a path holding the component after the `**`, which speeds up every walk under
  such a view. A view change on the same repository whose rule reaches every path took the delta
  from about 9 minutes to 22 seconds.
