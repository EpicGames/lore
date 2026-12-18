---
type: fix
---

- `lore-storage`: Fixed a command that reads or writes the local store on Windows failing, with
  `NotFound` for an offline read, when another program, such as a virus scanner or a search
  indexer, held one of the store's packfiles open as the command opened it. The command waits for
  the other program to let go, and fails as before if it holds the file for too long.
