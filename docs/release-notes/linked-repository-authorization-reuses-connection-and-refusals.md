---
type: improvement
---

- `lore-transport`: commands in instances with linked repositories authorize faster, most of all
  when the user has no access to some of the linked repositories. A command asks about such a
  repository once, and `lore service` reuses the refusal for up to five minutes or until
  `lore auth login`. A refusal never grants access.
