---
type: feature
---

- `lore-server`: the causal lock service serves `Renew`, which renews the locks a branch holds for
  the caller and renews nothing for another user; `Release`, which releases the locks a branch holds
  for the caller without concluding, whatever `conclude` says, and answers each entry once its
  release is done; `Status`, which reports each file's holder, when the lock came to it, when it
  expires and whether it is confirmed, a reservation included, for the one scope its stream's first
  request names; `Query`, which lists the held locks of the repository, a scope, a branch or a user,
  each field narrowing the list; and `ForceRelease`, with which an `Owner` or `Admin` releases the
  locks on files of a scope, each only while the branch and the user the request names, where it
  names them, hold it, so a lock that changed hands stays held and unreported, or every lock one
  user holds, answered in batches of one scope each as they are released. `Renew` and `Release` take
  write access and act on the one branch their stream's first request names; renewals are counted in
  `lore.causal_lock.lock.renewed` and force-releases in `lore.causal_lock.lock.force_released`. A
  release and a force-release send `resource_unlocked` for each holder branch and user, in several
  notifications for many locks, naming a path too long for one notification by its start and the
  hash of the whole path, as `resource_locked` does. A release or a force-release that fails partway
  answers, and announces, each lock it released before it fails. On a DynamoDB lock store, a release
  or force-release that can't tell whether it released a lock is left unanswered and ends the stream
  with `UNAVAILABLE`, and a client releases that file again: a release that then finds the lock gone
  answers it not released, the state it asked for. Such a release or force-release may send no
  `resource_unlocked`, as at any server failure.
- `lore-server`: a server with a causal lock store refuses to archive, or delete, a branch that
  holds a causal lock or reservation, with `FAILED_PRECONDITION`, until the lock is released, an
  `Owner` or `Admin` force-releases it, or its lease ends. On every lock store, a lock taken while
  the branch is being archived, or by an acquisition already open, can be missed, and stays held
  until it is released, force-released or expires; on a DynamoDB lock store, so can one taken just
  before, and so can one on a branch a restore or a rename brings back while it is archived.
  Archiving or deleting a live branch waits for the lock store to answer whether the branch holds a
  lock, and fails with `UNAVAILABLE` while the lock store can't be reached; deleting a branch
  already archived answers as before whatever the lock store answers.
