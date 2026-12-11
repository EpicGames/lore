---
type: fix
---

- `lore-server`: Fixed the `settings_hash` label of the `urc.server.up` metric changing between
  restarts of a server whose configuration had not changed. The hash now covers the merged
  configuration as written: the built-in `default.toml`, the configuration files and `LORE__`
  environment variables, together with the `RUST_LOG` log filter. Plugin and hook values, keys the
  server does not read, and differences of case now count toward it; defaults set in code do not.
  The hash takes a new value once on upgrade.
