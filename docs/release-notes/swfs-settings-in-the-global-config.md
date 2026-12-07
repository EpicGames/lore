---
type: feature
---

- `lore-revision`: The `[service.swfs]` table of the user-level `config.toml` sets how the Lore
  service mounts SWFS instances: `mount_limit`, the instances past which it refuses to clone or
  create another, in place of 64, and what each mount asks of SWFS, `num_write_threads`,
  `num_callback_threads`, `read_files`, `prefetch_mode`, `prefetch_max_jobs` and
  `prefetch_spread`. The service reads the table when it starts, and no command sets it.
