---
type: breaking
---

- `lore-revision`: A revision registers at most 1,048,576 links. Adding a link past that fails as
  `Oversized`, and a revision holding more fails to read its links.
- `lore-revision`: The delta of a revision is at most 1 GiB, about 89 million changes. A
  revision with a larger delta fails to read it as `Oversized`, on the server as on the client.
- `lore-revision`: The automatic text merge of a file both sides changed, in
  `lore branch diff --auto-resolve` and in a merge of links, leaves the file a conflict where one
  of its sides is larger than 64 MiB.
