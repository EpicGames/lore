---
type: breaking
---

- `lore-revision`: Fixed `lore repository dump` naming a link without the trailing `/` it gives
  a directory, in text and JSON output and in the C API's dump node events. A script that matches
  a link's name in the dump must expect the trailing `/`, or strip it.
