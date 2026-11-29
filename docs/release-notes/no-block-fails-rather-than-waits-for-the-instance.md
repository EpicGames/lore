---
type: breaking
---

- `lore-client`: `--no-block` (C API: `no_block` on `lore_global_args_t`) fails a command at once, rather than
  waiting, where opening the instance would wait for another command or process using it. The command fails with the
  new error code `LORE_ERROR_CODE_WOULD_BLOCK` (55), which is also its exit code, and releases what it took; retry
  later. Once the instance is open, the command runs as without the option. Another process holding the instance's
  stores for any reason counts as using it, as does work of the same process taking the stores' lock at that moment.
  In a process that runs several commands, such as the Lore service, a write command also fails while an earlier write
  command on the instance still flushes after completing, where that command changed the modified times the instance
  records. The option covers the commands that read or change the instance they run on, other than those below, and
  `lore repository info --local`.
- `lore-client`: `lore repository instance clone`, `lore repository instance move`, `lore repository instance delete`,
  `lore clone` and `lore repository create` run as without `--no-block`. A command run with it still waits for work of
  its own process loading the stores it opens, for a command of another process that runs on the instance with
  in-memory stores, and, for a read, while `lore repository instance clone` runs on the instance in its own process or
  waits to.
- `lore`: `no_block` also covers `lore_storage_open` on an instance. A call other than `lore_storage_open` with the
  global `in_memory` set takes no store's lock, so with `no_block` it fails at once only where it is a write call and
  another write call of its process runs on the instance. The field takes padding in `lore_global_args_t`, whose size
  and other fields are unchanged. A program built against this `lore.h` that sets `no_block` needs a library from this
  release, since an earlier one ignores the field and waits. A call relayed to the Lore service carries the field, so a
  client and a running service from either side of this release refuse each other's calls: stop a running Lore service
  with `lore service stop` after upgrading.
