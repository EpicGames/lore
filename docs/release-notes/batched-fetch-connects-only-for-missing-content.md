---
type: improvement
---

- `lore-revision`: Fetching a batch of content, such as the revisions and metadata a status or
  history reads together, connects to the remote only when the local store lacks part of it. A
  batch held locally in full needs no reachable remote and doesn't wait for a connect. Content
  the local store fails to look up is fetched from the remote instead of failing the batch.
