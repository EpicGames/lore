---
type: feature
---

- `lore-server`: `RepositoryService.RepositoryRename` renames a repository and keeps its ID, for
  a caller with `owner` or `admin`, or the repository's creator with `write`. The server asks the
  repository registry before it writes the rename, forwarding the caller's token, and refuses the
  rename with the registry's answer; a `RebacApi` registry cannot rename, and the rename answers
  `UNIMPLEMENTED`. A lookup by the old name answers `NOT_FOUND` once the rename has changed the
  metadata, and the old name is free for another repository. A rename that stopped after the
  registry accepted completes when it is sent again, and a rename to the name the repository
  already has repairs its name mapping. Each successful rename publishes a `RepositoryRenamed`
  notification event (with an empty `previous_name` when the new name was already in place) on the
  built-in notification service; servers using a `notification.mode` plugin deliver the event once
  the plugin implements `NotificationSender::repository_renamed`. The counter
  `num_repositories_renamed` counts renames.
