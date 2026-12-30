---
type: feature
---

- `lore-client`: Against a server that serves causal locks, `lore lock acquire`, `release`, `status`
  and `query` use the causal lock service. Each path is followed through its links to the repository
  that owns its file, and its lock is taken there, so one linked file reached through two mounts has
  one lock. An acquisition refuses a path behind a link that doesn't follow the branch, or that the
  instance's revision doesn't hold, without asking the server: by default it then asks for no lock,
  and with `--partial` it goes on with the other files. A path that names a directory fails
  `acquire`, `status`, `query` and `release` as an invalid path. Files go to the server in one
  transaction for each repository, or, past the server's cap on one transaction, in consecutive
  parts of that cap, each confirmed before the next starts. By default a denial cancels its part and
  stops the command, keeping what earlier parts took; `--partial` keeps the locks each part grants
  and runs every part. A file the command didn't take because it stopped first, and one whose lock
  it couldn't read, or read back as an unconfirmed reservation, after a failed confirm, are listed.
  `--override-indeterminate` and `--owner <user>` ask for a lock as a repository `Owner` or `Admin`.
  A denial names the file and what to do: for a branch behind the file's chain latest, the revision,
  its branch, author and date, and the merge that catches the branch up. A lock granted under
  advisory chain enforcement warns of the denial strict enforcement would give. `lore lock status`
  reports a file's lock whichever branch of its scope holds it, `--branch` choosing only the scope.
  `lore lock release --force` releases the locks it names whoever holds them; with no paths it
  releases the branch's locks, and leaves held one that moves to another branch, or to a user other
  than the one `--owner` names, after it listed them. `lore lock release --force --holder <user>`
  releases every lock that user holds in the repository, and the user's reservations; with
  `--dry-run` it lists the user's held locks only. Against a server
  that doesn't serve causal locks, the commands use the original lock service and warn once that
  its locks have no causal protection. Through either service, a forced release that
  releases any lock ends with how many it released.
