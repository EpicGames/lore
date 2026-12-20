type: improvement
---

- `lore-transport`: a failed gRPC connection to a `lores://` remote now says that the scheme
  requires the server to serve TLS and points at the `remote_url` reference for `lores://` vs
  `lore://`, instead of leaving a bare `transport error` when the server answers in plaintext.
