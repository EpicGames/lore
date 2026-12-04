---
type: fix
---

- `lore`: Fixed `lore history`, `lore file audit`, and `lore lock` failing to resolve user display
  names when listing a large number of distinct users. A lookup that fails for some users keeps
  the names resolved for the others.
- `lore-capi`: Fixed `lore_auth_user_info` failing on large lists of distinct user IDs. The call
  fails only when every user directory request fails; a user ID whose request failed gets no event.
