---
type: improvement
---

- `lore-client`: On Windows, commands start faster because `lore` no longer loads the Windows shell
  and user interface libraries at start.
- `lore`: On Windows, Lore finds its configuration and data folders below `%LOCALAPPDATA%` where the
  variable holds an absolute path, and asks Windows for the Local AppData folder only where it
  doesn't. A process whose environment sets the variable to another folder looks there for Lore's
  logins, settings and shared-store registrations: unset the variable for that process.
