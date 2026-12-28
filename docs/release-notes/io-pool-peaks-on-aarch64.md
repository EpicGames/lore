---
type: fix
---

- `lore-io`: Fixed recording a peak of the file operation pool's threads or queued jobs stalling
  for up to milliseconds while the peak is read at the same time, on LSE-capable aarch64 Linux
  systems running a generic aarch64 build.
