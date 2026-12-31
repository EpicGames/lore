---
type: breaking
---

- `lore-client`: `lore lock release`, against a server that doesn't serve causal locks, fails where a
  request failed and none reported a released lock, with that request's error and exit status. It said
  that no lock exists and exited with 0 where it asked for the files in several requests and the others found
  no lock, and where the connection dropped, or the server's lock store became unavailable, before the
  answer arrived. A script that took that exit status as a released lock has to run the release again.
- `lore-server`: `urc.lock.LockService.Unlock` answers `OK` with the resources whose lock it
  released, which can be fewer than the request names, where it answered `NOT_FOUND` because one of
  them had no lock. For a repository `Owner` or `Admin` on the `aws` lock store, it answered `OK` with
  every resource. Read the resources in the answer to learn which locks are gone. It answers
  `NOT_FOUND` where none of them has a lock.
- `lore-capi`: `lore_lock_file_release` completes with the failed request's code in those cases, where
  it completed with 0 and sent `LORE_EVENT_LOCK_FILE_RELEASE_BEGIN` with `not_found` set. Handle that
  code as any failed release, and call it again.
- `lore-revision`: `LockStore::unlock_resources`, which a lock store plugin implements, releases the
  locks that are held on the resources it is given and answers those resources, and fails with
  `LockNotFound` only where none of them has a lock. A plugin that fails the whole call for one missing
  lock builds as before and keeps the other locks held: change it to leave that resource out. Fail
  with `SlowDown` only where nothing was released: the client then calls again, and takes a lock that
  is missing for one that nobody held.
