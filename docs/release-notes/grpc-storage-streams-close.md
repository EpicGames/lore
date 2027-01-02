---
# SPDX-FileCopyrightText: 2026 wraith321
# SPDX-License-Identifier: MIT
type: fix
---

- `lore-transport`: Fixed stalls in long-running clients that reuse a gRPC connection.
  Storage streams stayed open after their sessions ended, so new requests could wait
  for a server or proxy to free a stream.
