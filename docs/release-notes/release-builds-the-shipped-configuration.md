---
type: breaking
---

- `build`: `cargo build --release` builds Lore as published releases are built: optimized across
  the whole program, aborting on a panic, and with neither debug assertions nor integer overflow
  checks, so an integer overflow wraps. It takes much longer and more memory to build than before.
  Develop and run tests on the default `dev` profile, `cargo build` and `cargo test` without
  `--release`. `--profile release-lto` no longer exists, and a build that names it fails: build
  the shipped binaries with `--release`, into `target/release` rather than `target/release-lto`.
