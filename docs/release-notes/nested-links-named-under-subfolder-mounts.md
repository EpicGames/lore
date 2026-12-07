---
type: fix
---

- `lore-revision`: Fixed `lore link list`, `lore link list --staged`, `lore repository dump` and the
  link branches `lore branch create` and `lore branch merge` report naming a link nested inside a
  mount of a folder by its path in the linked repository joined to the mount, such as `hh/N/xb` for
  a link at `N/xb` of a repository mounted at `hh` from `N`. Each names the path the working tree
  holds it at, `hh/xb`, once for each mount of the repository whose folder holds it, and leaves out
  links outside every such folder. `lore repository dump` lists the content of the folder a mount
  exposes directly under the mount, one `--max-depth` level below it.
