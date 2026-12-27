---
type: improvement
---

- `lore-storage`: Opening a local immutable store with every bucket loaded, as `loreserver` opens
  its stores, makes fewer file-system calls and, unless the store's `index` directory is a symbolic
  link, leaves no empty directories or packfiles behind: each of the store's 256 groups that has no
  packfiles gets its directories and first packfile only when data is first written into it, or
  when one of its entries points into a packfile it lacks. Writing the store's index also makes
  fewer file-system calls.
