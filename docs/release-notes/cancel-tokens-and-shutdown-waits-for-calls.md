---
type: feature
---

- `lore-capi`: The C API gains cancel tokens: `lore_cancel_token_create`, `lore_cancel` and
  `lore_cancel_token_destroy`, and the `cancel_token` field of `lore_global_args_t`, which takes
  padding the structure already had. A call whose token is cancelled before it starts completes at
  once with `LORE_ERROR_CODE_CANCELLED`, and sends no per-item events, unless its reference says
  "This call does not take a cancel.". No call stops part way when its token is cancelled while it
  runs yet: each says "This call does not take a cancel yet." and runs to its end.
- `lore-capi`: Every call delivers `LORE_EVENT_COMPLETE` only once its own work has ended, except
  the delivery of a notification subscription. Work the library goes on with for itself, such as
  a delayed flush of the stores, can run on after it. A buffer the caller lends to a call, to read
  or to write, is the caller's to keep valid until `LORE_EVENT_COMPLETE`.
- `lore-capi`: `lore_shutdown` refuses new calls, cancels the calls still running and ends every
  notification subscription, then waits up to 10 seconds for every call to deliver
  `LORE_EVENT_END`. It ends the library and returns 0 once every call has. Where a call is still
  running, it ends nothing and returns `LORE_ERROR_CODE_CALLS_STILL_RUNNING`, and a later
  `lore_shutdown` waits again. Called from inside an event callback, it returns
  `LORE_ERROR_CODE_SHUT_DOWN_IN_CALLBACK` and changes nothing. Called once the library has ended,
  it returns `LORE_ERROR_CODE_SHUT_DOWN` as before.
- `lore-capi`: Cancelling the token of `lore_notification_subscribe` after its
  `LORE_EVENT_COMPLETE` ends the subscription, as `lore_notification_unsubscribe` does, and its
  `LORE_EVENT_END` follows.
