---
type: fix
---

- `lore-server`: Fixed server reads of revision data, of the revision list cache and of the files
  an automatic text merge reads, which allocated whatever size the stored content declared, and
  could end the server process. Each read is refused as `Oversized` past a limit the server sets,
  a revision list cache entry past it is rebuilt, and a file too large to merge is left a conflict.
- `lore-server`: Fixed setting branch or repository metadata that holds a large binary value,
  which made the server read the whole value into memory only to check that it exists. The
  server checks that every fragment of each binary value a set adds is stored, without reading
  the value, and doesn't check again a value the metadata already holds. A set during a failure
  of the server's storage fails with `INTERNAL` rather than `NOT_FOUND`.
- `lore-client`: Fixed `lore branch metadata set --binary` and `lore repository metadata set
  --binary` with a large file, which uploaded only the part of the value that names the rest, so
  the server could lack the rest of the value. Every part of the value that the server lacks and
  the client has not sent to it before is uploaded, and so is every such part of metadata too
  large to be stored as one part.
