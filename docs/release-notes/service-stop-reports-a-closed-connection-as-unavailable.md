---
type: fix
---

- `lore`: Fixed `lore service stop` sometimes exiting with 255 (internal error) against a Lore
  service that closes the connection without answering, as a service of an earlier release or one
  that is stopping does. It exits with 32 (service unavailable), as `lore service status` does for
  such a service, and `lore_service_stop` returns 32 where it returned -1. A move with `lore
  service set-external-directory` likewise refuses such a service with 51 (mounts busy), where it
  could fail with 255.
