---
type: fix
---

- `lore`: Fixed a call carried out by the Lore service delivering `LORE_EVENT_END` to its callback
  twice. Every such call did so in 0.10.1 and later releases. `[service] use_automatically` sends
  a program's calls to the service. A C API host that releases its state for a call on
  `LORE_EVENT_END` could release it twice. Each call delivers one `LORE_EVENT_END`, as its last
  event.
