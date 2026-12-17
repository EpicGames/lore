---
type: improvement
---

- `lore-revision`: Updated the SWFS library to the release that ships with `EpicVFS` 0.49.1. It
  works with `EpicVFS` 0.48.0, as the library before it did, so no driver update is needed.
- `lore-revision`: `lore clone --vfs swfs` and `lore repository create --vfs swfs` fail with an
  error that says why when the `EpicVFS` driver refuses the mount: the driver is not installed, it
  is not loaded and the process is not allowed to start it, it did not start, or it has no room for
  another mount. The error names the mount path and, except where the driver did not start, what
  to do: there it gives the reason Windows gives. A mount past the 256 the driver attaches is
  refused in this way. A Lore service that cannot mount its registered SWFS instances when it
  starts logs the same reason and keeps running.
