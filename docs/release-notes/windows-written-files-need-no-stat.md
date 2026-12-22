---
type: improvement
---

- `lore-revision`: On a Windows working tree on NTFS or ReFS, Dev Drive included, `lore sync`,
  `lore branch switch`, `lore reset`, `lore branch merge` and the other commands that update files
  in an instance, other than `lore clone` and `lore file write`, no longer read each small file
  they write again to record its modified time.
