---
type: breaking
---

- `lore-server`: The repository metadata keys `lock-enforcement` and `chain-enforcement` each take
  `strict` or `advisory`, and a repository that sets neither is strict on both. Nothing decides
  anything from them yet. A change of either, setting or removing it, takes a repository `owner`
  or `admin`, beside `write`, as a change of `unmergeable` does, or `write` alone on a server
  without `[server.auth]`; any other value is refused as invalid arguments. A server before this
  release accepts either key from a `write`-only caller, so review both keys once a rolling deploy
  finishes.
- `lore-revision`: the repository metadata keys `lock-enforcement` and `chain-enforcement` are
  built in. `lore repository metadata clear` without a key removes only the keys that aren't built
  in, so it keeps both, and a clear that names either fails with `InvalidArguments` (3). To return
  a key to the default, set it to `strict`.
- `lore`: A client and a Lore service of different releases refuse each other's commands, with
  exit code 32: upgrade them together, and after upgrading run `lore service stop`, so that the
  client starts a service of its own release. A C API integrator reads each repository's two
  enforcement settings on its repository data event, in the `lock_enforcement` and
  `chain_enforcement` fields that `lore_repository_data_event_data_t` gains, of the type
  `lore_enforcement_t`, and builds against this release's `lore.h`.
