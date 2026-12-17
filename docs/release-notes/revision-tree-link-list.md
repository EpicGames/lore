---
type: feature
---

- `lore`: `lore_revision_tree_link_list` reports the links of a loaded revision tree, one
  `LORE_EVENT_REVISION_TREE_LINK` each, before `Complete`: the link node, the linked repository,
  the revision the link pins, the branch it follows (zero where it follows the branch of the
  revision holding it), its link flags and the node id of the folder it exposes. It reads nothing
  from the linked repository. A recorded link whose node is no longer a link of the tree, as a
  revision written through the revision tree API can hold, isn't reported.
