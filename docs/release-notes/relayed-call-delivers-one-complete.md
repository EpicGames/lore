---
type: fix
---

- `lore`: Fixed a call carried out by the Lore service delivering `LORE_EVENT_COMPLETE` to its
  callback twice, which could report two different outcomes. This happened when reading the call's
  result failed after the service had completed the call, for example because the connection to the
  service broke or the service sent a reply the client did not expect at that point. The callback
  received the service's `LORE_EVENT_COMPLETE`, then a second one with a failure, and the call
  returned that failure. A `lore` command run through the service reported the failure and exited
  with an error status. Such a call delivers the service's `LORE_EVENT_COMPLETE` alone, then
  `LORE_EVENT_END`, and returns the service's status. Lore logs the failure, such as the broken
  connection or the unexpected reply, as a warning in its log file, where one is configured. The
  `lore` CLI always configures one.
