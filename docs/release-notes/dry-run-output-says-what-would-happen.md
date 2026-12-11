---
type: fix
---

- `lore-client`: Fixed `--dry-run` of `lore reset`, `lore push`, `lore auth logout`,
  `lore auth clear`, `lore repository verify`, `lore link add`, `lore link update`,
  `lore link remove`, `lore layer add` and `lore layer remove` printing the same output as a
  real run. A dry run now says what the command would do, such as `Would reset …`,
  `Would push revision …` or `Would add link at …`, and `lore repository verify --dry-run` marks
  its result with `(dry-run)`. Output without `--dry-run`, and `--json` output, are unchanged.
