---
type: feature
---

- `lore-server`: the repository service answers `ScopeCreate`, `ScopeGet`, `ScopeRename` and `ScopeArchive`, which
  manage the scopes of the repository a request's metadata names. A scope has an id its creator generates and a name
  unique among live scopes regardless of case. Creating one needs write access, and a repeated create with the same id
  and name answers the existing scope. A create of an archived scope's id restores the scope under the requested name,
  with write access, as a create of an archived branch's id restores the branch. Renaming and archiving a scope need
  repository administration, or to be the scope's creator. Every repository has a default scope, named `default`,
  whose id derives from the repository's: it is answered without being stored, its name is reserved, and it can't be
  renamed or archived. Nothing enforces scopes yet. The server counts each create, rename, archive and restore that
  succeeds in `scope.lifecycle`, by `verb`. A client against an older server gets `UNIMPLEMENTED`.
- `lore-client`: `lore scope create <name> [--id <id>]`, `lore scope info <id|name>`, `lore scope rename <id> <name>`
  and `lore scope archive <id>` manage the scopes of the repository through these requests. `lore scope create` prints
  the scope's ID, and given the `--id` of an archived scope it restores that scope under the name. It refuses `default`,
  in any case, and any name a branch can't take, with `InvalidArguments` (3), before it asks the remote, as
  `create --id`, `rename` and `archive` refuse the default scope's ID. Each write under `--dry-run` sends no request. A
  scope the remote doesn't hold, or a name that names no live scope, fails with `NotFound` (79), and a taken name with
  `AlreadyExists` (59). A name or an ID the remote refuses, and a write the state of the scope refuses, such as a rename
  of an archived scope, fail with `InvalidArguments` (3). Against a server that predates scopes, each command fails with
  `NotSupported` (9), saying the server needs updating. Each code is also the exit status of `lore`. See
  [Isolate work in a scope](../how-to/isolate-work-in-a-scope.md).
- `lore-capi`: `lore_scope_create`, `lore_scope_info`, `lore_scope_rename` and `lore_scope_archive`, each with an
  `_async` form, run these commands, and the `id` of `lore_scope_create_args_t` is the scope's ID, empty for a new
  one, and an archived scope's ID restores that scope. Each reports the scope it acts on in a `lore_scope_event_data_t`,
  with the scope's ID, name, creator, creation time and `archived`, through `LORE_EVENT_SCOPE_CREATE`,
  `LORE_EVENT_SCOPE_INFO`, `LORE_EVENT_SCOPE_RENAME` and `LORE_EVENT_SCOPE_ARCHIVE`.
- `lore-server`: the generic mutable-store store and compare-and-swap refuse the scope key types, which only the scope
  requests write.
- `lore-capi`: `lore_key_type_t` gains `LORE_KEY_TYPE_SCOPE_METADATA` (8) and `LORE_KEY_TYPE_SCOPE_ID` (9), and the
  error codes gain `AlreadyExists` (59), a generic code for a resource that exists already or is held by another.
  The scope RPCs answer `ALREADY_EXISTS` for a taken name, a create that repeats a live scope's id with another
  request, and a rename or restore that another write of the scope recorded itself ahead of.
