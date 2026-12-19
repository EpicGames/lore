---
type: feature
---

- `lore-capi`: `lore_repository_clone` and `lore_repository_create`, and their `_async` forms, stop
  when their cancel token is cancelled while they run in the calling process and make an ordinary
  instance, and complete with `LORE_ERROR_CODE_CANCELLED`. Cloning stops before it removes the Lore
  directory `force` replaces, before each read from the remote ahead of creating the instance, while
  it waits for the connection to the remote, for another call on the same path or for the instance's
  stores, before it loads the revision, before each directory, linked tree and file it walks, and
  between the fragments of a large file. Stopped before it creates the instance, it leaves nothing,
  apart from removing the Lore directory `force` replaces; stopped before its files, an instance
  with no current revision; stopped during its files, an instance on the cloned revision whose
  working tree holds whole, kept and missing files, and large files at full size whose rest is
  zeros, which a status with scan reports as modified. Creating the instance and the records that
  end cloning run to their end, and a call cancelled there reports its own status. A create stops
  only before it removes the Lore directory `force` replaces, while it waits for the connection to
  the remote or for its repository service, and before it asks the remote to create the repository,
  or, offline, before its first write; from there it runs to its end. A connect a cancelled call
  waited for runs to its end, and a later call takes the connection it established. Cloning or
  creating a virtual instance stops only where its token is cancelled before the call starts, and
  the caller's cancel does not stop a call once it is relayed to the service process.
