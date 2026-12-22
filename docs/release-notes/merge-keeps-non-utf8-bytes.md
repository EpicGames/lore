---
type: fix
---

- `lore-revision`: Fixed a text merge rewriting a byte that is not valid UTF-8 past the first 4 KiB of a file as U+FFFD. Such a file now stays in conflict, as it does when the byte is in the first 4 KiB.
