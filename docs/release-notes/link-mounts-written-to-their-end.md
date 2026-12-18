---
type: fix
---

- `lore-revision`: Fixed a failed write at one mount of a repository linked at several paths leaving
  the other mounts partly written. This affected commits through such a link, `lore link update`,
  and resolving a conflict at such a mount. Each other mount whose write started now finishes it
  before the failure is reported. Where one mount refuses for a local change, a mount whose check
  passed keeps the executable bits it gave files that already held their new content.
