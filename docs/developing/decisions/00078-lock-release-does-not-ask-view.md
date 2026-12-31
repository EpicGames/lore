---
status: accepted
date: 2026-12-30
---

# ADR-00078: A lock release doesn't ask the view about a file it names

## Context and Problem Statement

[ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) had every lock command ask both path filters about a path the user names: the view, and the ignore rules for a path the tree doesn't track. A release of a file outside the view therefore released nothing and succeeded. The user believed the lock was gone, while it still kept everyone else from locking the file.

A user can hold the lock on a file outside the view. They can narrow the view after they take the lock, or take the lock from another instance. `--force` released it, but a forced release also releases a lock that another user holds by then, where the user may do that.

Should a release ask the view about a file it names?

## Decision Drivers

- A command that succeeds has done what the user asked.
- A lock is a record on the remote, held for a branch and a user. The view says what one instance writes to disk.
- Giving back a lock of one's own needs no option that can also take another user's.

## Considered Options

- Release the lock whether or not the view keeps the file.
- Keep the lock, and name the file as not released.
- Keep the lock, name the file, and fail.

## Decision Outcome

Chosen option: "Release the lock whether or not the view keeps the file", because the view says nothing about who holds a lock, and only this option acts on what the user asked.

A release treats a path outside the view as it treats one inside it. It asks the remote to release the file's lock, and it fails where the revision doesn't hold the path. The ignore rules keep their part: a release leaves out a path they name that the revision doesn't hold, and says so.

This supersedes [ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) in one respect: a release doesn't ask the view about a path the user names. The rest of what it decided stands, and the other lock commands ask the view as before.

### Consequences

- Good, because a user can release a lock they hold from any instance whose revision holds the file, whatever its view.
- Good, because a user gives back their own lock on a file outside the view without `--force`.
- Bad, because the lock commands differ. Acquiring a lock, reporting its status and querying it by path still ask the view, so a user can release a lock that `lore lock status` doesn't list.
- Bad, because a release that names a missing path below a directory outside the view fails, where it succeeded.

## Pros and Cons of the Options

### Release the lock whether or not the view keeps the file

- Good, because the user asks once, with no second command.
- Bad, because a release and the other lock commands treat a file outside the view differently.

### Keep the lock, and name the file as not released

- Good, because every lock command asks the same filters.
- Bad, because the user has to release again with `--force`, which can release another user's lock.

### Keep the lock, name the file, and fail

- Good, because a script learns that the lock is still held.
- Bad, because the user has to release again with `--force`, and an integration's release of files on both sides of the view fails.

## More Information

- [ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) is the record this one supersedes in one respect.
- [The system design](../../explanation/system-design.md#124-filtermode-which-filter-applies-when) describes which operations ask which filter.
