---
type: breaking
---

- `lore`: `lore_revision_tree_add` and `lore_revision_tree_modify` refuse an entry whose `mode`
  sets any of bits 13 to 15 (`0xE000`), which Lore reserves, with
  `LORE_ERROR_CODE_INVALID_ARGUMENTS` naming the entry. Bits 0 to 12 remain the caller's and are
  stored as given, Lore reading bit 0 as the executable bit, and a modify keeps the node's own
  bits 13 to 15, as does an add that restores a deleted node. `lore_revision_tree_node_info`,
  `lore_revision_tree_list_children`, `lore_file_info` and the repository state dump report bits
  0 to 12 of a node's mode and leave bits 13 to 15 out, so a caller writing back a mode it read
  isn't refused.
- `lore-server`: The thin client's revision tree stream reports bits 0 to 12 of each entry's mode
  and leaves bits 13 to 15 out.
