---
type: breaking
---

- `lore`: C API: `lore_revision_info_args_t` appends `repository`, which grows the struct.
  Rebuild against the new `lore.h`; a zero-initialized struct keeps today's behaviour. A client
  and a Lore service built on either side of this change refuse each other with
  `ServiceUnavailable`, so update them together.
