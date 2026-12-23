---
type: improvement
---

- `lore-client`: `lore commit` run without the Lore service opens the repository's stores once
  where its steps follow one another without a pause, rather than again for each step: the
  listings of staged links and layers, the commit and the lookup of user names. Each step but the
  lookup keeps the stores, with their locks, for at most a second, for the step after it. A
  message prompt that waits longer opens them again.
- `lore-storage`: Opening a repository's stores copies less memory.
