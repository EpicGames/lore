---
type: feature
---

- `lore-server`: `[tokio] io_threads` sets the number of threads in the file I/O pool, in place
  of `min(2 × cores, 16)`, from 2 to 128. `LORE_IO_POOL_THREADS` takes precedence. Under
  `LORE_MAX_THREADS` the pool takes an even share of the limit with the core runtime, and with
  the net runtime where it runs one thread per processor, up to the size set.
