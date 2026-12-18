---
type: fix
---

- `lore`: Fixed `lore_revision_tree_add` adding a link without recording it in the links of the
  revision, so that pushing the revision did not push the linked repository with it, creating a
  branch from it did not create the branch in the linked repository, and `lore link list` did not
  show it. A link entry records the link, which exposes the whole linked repository and follows the
  branch of the revision holding it, or takes the branch and link flags of the revision's other
  links to the same repository. The add reads the revision a link pins, and rejects a link to a
  revision the store does not hold, a link that would link a repository into itself, and a link to
  a repository the revision already links at another revision. A link added under the name of a
  link deleted on the handle comes back with its new target and is recorded again.
