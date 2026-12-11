---
type: fix
---

- `lore-client`: Fixed `lore branch archive --dry-run` archiving the branch on the remote, and on the remotes of the
  layers and links it cascades to. A dry run now only asks the remote whether it holds the branch. It prints
  `Would archive branch <name>` followed by where the archive would reach the branch: `locally and on the remote`,
  `locally` or `on the remote`. A real run still prints `Archived branch <name>`. A branch found in neither place
  fails as a real run does. If the remote can't be reached, the dry run fails with the connection error, as a real run
  does. The help for `--dry-run` now says a dry run changes nothing locally or on the remote, not only on the local
  file system.
