---
type: feature
---

- `lore-client`: `lore repository rename --name <new-name> [url]` renames a repository on its
  remote and keeps its ID, so existing instances, links and layers keep working without a new
  clone. The URL is a full URL, or a bare name or ID resolved against the current instance's
  remote; without one, the command renames the repository of the current instance. The old name
  is free once the rename completes, and a clone or lookup by it finds no repository. The rename
  takes the permission a delete takes. A rename the remote may have stopped after its checks
  passed fails with exit code 54 and names the repository by its URL and ID: running the same
  rename again is safe and completes it, and if another repository has taken the new name
  meanwhile, a rename back to the old name abandons it. With `--offline` the command fails with
  exit code 111 (no remote) and doesn't contact the remote.
