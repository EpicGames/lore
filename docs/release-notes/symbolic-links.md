---
type: breaking
---

- `lore-revision`: Revisions can track file and directory symbolic links whose targets stay inside the repository. New revisions use a format older Lore clients refuse, so upgrade clients before syncing or checking out revisions made by this version.
