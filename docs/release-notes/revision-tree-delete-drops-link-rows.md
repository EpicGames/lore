---
type: fix
---

- `lore`: Fixed `lore_revision_tree_delete` leaving a deleted link recorded in the revisions
  committed after it, so that pushing them still pushed the linked repository with them, and
  creating a branch from them still created the branch in the linked repository. Deleting a link,
  or a directory holding links, removes them from the links the revision records, whether the
  loaded revision held them or the handle added them. A link deleted so and added back under its
  name through `lore_revision_tree_add` comes back without its record, so push and branch creation
  don't follow it.
