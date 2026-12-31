# Lore error handling standards

This document defines the standard patterns for error handling and error propagation across the Lore codebase.

## Overview

Lore uses a layered error handling approach:

1. **Discrete error types** — One `thiserror` struct per FFI code, all declared in `lore-base/src/error.rs`.
2. **Error sets** — Per-module `#[error_set]` enums naming the discrete types that module can produce.
3. **Forwarding** — Moving an error between sets with `.forward`, preserving variants and trace (see section 3).

A C API consumer reads a failure as the error code on `status`, the return value, and the `error` detail on the `Complete` event. See [section 2](#2-ffi-error-reporting-contract).

---

## 1. Defining error types

There are two layers, and they are not interchangeable.

**Discrete types** live in `lore-base/src/error.rs`, one per FFI code. That file
is the single source of truth for code allocation; a new one takes the next free
number:

```rust
// FFI code 31
#[derive(Debug, Clone, Error, FfiError)]
#[error("invalid path: {path}")]
#[ffi_code(31)]
pub struct InvalidPath {
    pub path: String,
}
```

**Error sets** are per-module enums naming the discrete types that module can
produce. The variant name *is* the discrete type name, so the type must be in
scope:

```rust
#[error_set]
pub enum SetError {
    InvalidArguments,
    NotFound,
    InvalidPath,
}
```

The macro adds an `Internal` variant, `is_*()` predicates, `From` impls, and the
`forward` machinery.

**Guidelines:**

- Declare only the variants callers can actually act on. A set that names
  everything tells a caller nothing, and forces the same breadth on every set
  that forwards into it.
- Reuse a discrete type from `lore-base` before adding one.
- Error messages should be user-readable; they reach the caller as
  `LoreErrorDetail.message`.

---

## 2. FFI error reporting contract

This section describes what a consumer of the C API reads on a failure.

### The code carries on `status` and the return value

A failed operation reports its FFI error code in two places:

- The synchronous entry points return the FFI error code as their `int32` result, and `0` on success.
- The `Complete` event carries the same code in its `status` field: `0` on success, the FFI error code on failure.

The synchronous return value and `Complete.status` always agree, because both derive from the same outcome. An asynchronous (`_async`) entry point returns `void`, so for those callers `Complete.status` is the only place the code arrives.

### The error detail on the `Complete` event

The `Complete` event also carries a `LoreErrorDetail` in its `error` field. It is the empty default on success and the populated detail on failure:

| Field | Type | Meaning |
| --- | --- | --- |
| `error_code` | `i32` | The error's FFI code. `0` on success, `-1` for an internal error. |
| `message` | `LoreString` | The error message. Empty on success. |
| `trace_locations` | `LoreArray<LoreTraceLocation>` | The captured trace, one entry per location. Empty when no trace was captured. |

Each `LoreTraceLocation` holds a `file`, a `line`, a `column`, and a per-location `context` string. A consumer reconstructs where the error was created or forwarded from these entries, without server logs.

`status` and `error.error_code` always hold the same value, by construction.

### `lore_error_code_t` names every code

`lore_error_code_t` in `lore.h` is the C name of every error code: one enumerator for each discrete type in `lore-base/src/error.rs`, named after it and equal to its code, beside `LORE_ERROR_CODE_NONE` (`0`) and `LORE_ERROR_CODE_INTERNAL` (`-1`). `status`, the return value and `error_code` are `int32_t` and carry its values. The Rust enum behind it is `LoreErrorCode`, beside the registry. `LoreErrorCode::from_ffi_code` turns an error's code into it, and a code no type carries into `Internal`.

The revision-tree API's per-item events carry a `lore_error_code_t`: the code of the failure that ended the item. A failure of the State can report any code of the State's error set there, while `Complete` reports the verb's own code. The storage API's per-item events carry a full `lore_error_detail_t` instead. A lock acquisition's `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED` carries a `lore_error_code_t` for each file it didn't take: the code of the file's reason, or the code that stopped the call for a file whose transaction took nothing, never opened, or whose lock is unknown. A lock renewal's `LORE_EVENT_LOCK_FILE_NOT_RENEWED` carries `LORE_ERROR_CODE_LOCK_NOT_FOUND` for each file whose lock the branch doesn't hold for the caller.

### Error code allocation

Every discrete error type carries an `#[ffi_code(N)]`, and all of them are declared in `lore-base/src/error.rs`. The codes are allocated in blocks by the kind of failure they report, so a consumer can branch on a range when it only cares about the category and on the exact value when it cares about the specific error.

Every code is also a process exit status. The CLI returns the failing error's code from `main` as `ExitCode::from(code as u8)` (`lore-client/src/cli/client_main.rs`). That fixes two things: every code must fit in a `u8`, and no code may land on a value the shell or the OS already spends on something else. A `lore` command that exited 130 would be indistinguishable from one the user killed with Ctrl-C. The reserved rows below are those values, and no group block overlaps one.

| Range | Group | Meaning |
| --- | --- | --- |
| 0 | *reserved* | Success. |
| 1 | *reserved* | The CLI's own general failure (`ExitCode::FAILURE`), and the shell's generic error. |
| 2 | *reserved* | The CLI's usage exit, and the shell's "misuse of a builtin". |
| 3–15 | Input and validation | The request itself was malformed or names the wrong kind of thing. |
| 16–27 | Authentication and authorization | The caller isn't known, or is known and not permitted. |
| 28–39 | Connectivity and availability | The remote couldn't be reached or isn't currently serving. |
| 40–55 | Repository state | The repository is in a state that refuses the operation. |
| 56–63 | Already exists | Creating a resource that is already there. |
| 64–78 | *reserved* | The BSD `sysexits.h` codes (`EX_USAGE` through `EX_CONFIG`). |
| 79–99 | Not found | A named resource doesn't exist. |
| 100–109 | *reserved* | Not allocated: older Lore releases report 101, 102 and 103 as categories of error. |
| 110–117 | Configuration | Something the operation needs was never configured. |
| 118–125 | Resource limits | A size, depth, or efficiency bound was hit. |
| 126–128 | *reserved* | The shell's "found but not executable", "not found", and "bad argument to exit". |
| 129–192 | *reserved* | `128 + signal`, i.e. killed by a signal. 130 is Ctrl-C, 137 is `SIGKILL`, 143 is `SIGTERM`. |
| 193–200 | Library lifecycle | The library can't serve the call. |
| 201–208 | Lock denials | The lock service refused a file's lock to the branch. |
| 209–254 | *reserved* | Free for future groups. |
| 255 | *reserved* | `Internal`, which is `-1` truncated to a `u8`. |

The trait carries a code as `i32` rather than a `u8` because `Internal` is `-1`, which isn't a code allocated here. A caller reading the library's `int32` return value or `Complete.status` sees `-1`; a caller reading the CLI's exit status sees 255.

**Adding an error type:** put it in the block that matches its group and take the next free code in that block. Never renumber an existing code to close a gap — the gaps are the headroom that keeps a group contiguous, and the tests hold every block clear of the reserved values, so anything taken from that headroom is a usable exit status. New groups come out of 209–254. A type whose name ends in `NotFound` goes in the not-found block even when it belongs to a subsystem with errors elsewhere: `PluginNotFound` sits with the other not-found codes, not with the other plugin codes. The tests in `lore-base/tests/unit/error.rs` hold these invariants: register the new type in `registry()` there, and they check its code against its group's block, against every other code, and against the reserved ranges. Add its variant to `LoreErrorCode`, with its code and its one-line meaning as the doc comment, and its arm to `LoreErrorCode::from_ffi_code`: `#[derive(FfiError)]` fails to compile a type that lacks either, or one with another code. A type's name is its enumerator's name in `lore.h`, so a type keeps its name as it keeps its code.

Codes can only be allocated in that file. `#[derive(FfiError)]` expands to a reference to `__ffi_code_registry_marker`, resolved where the derive is written, and only `lore-base/src/error.rs` declares it — so a `#[ffi_code(N)]` anywhere else fails to compile with `cannot find value __ffi_code_registry_marker in this scope`. An error type that never crosses the FFI boundary should not carry a code at all: use a plain `thiserror` enum rather than an `#[error_set]`, which would demand one for every variant type.

### Memory lifetime

The library owns all error-detail memory. The pointers a consumer reads from `LoreErrorDetail` and `LoreTraceLocation` (the strings and the trace array) are valid only for the single callback invocation that delivers the event. A consumer that keeps any of this data must copy it out before the callback returns.

---

## 3. Moving an error between types

Everything here comes from `lore_error_set::prelude`. Always import the prelude
glob rather than individual traits — see [section 3.4](#34-internal-is-a-compile-error-on-an-error-set).

`emit_map_err`, `debug_map_err`, `emit()` and `debug()` are **gone**. They logged
at the mapping site and carried no trace; the replacements carry a trace that
surfaces in `LoreErrorDetail.trace_locations` and log nothing.

### 3.1 Choosing

| Situation | Use |
| --- | --- |
| Source is an error set, target declares its variants | `.forward::<Target>("context")` |
| Source is an error set that over-declares | `.forward_any::<Target>("context")` |
| Source is foreign, caller can act on it | construct a named type from `lore-base/src/error.rs` |
| Source is foreign and unhandleable | `.internal("context")` |
| Translating one discrete type to another | `chain_err_from(source, "context")` |

The context string is mandatory and lands on the trace, so write what was being
attempted, not what failed.

### 3.2 `forward` and `forward_any`

`forward` is the default. It requires at compile time that the target declares
every variant of the source, so nothing is lost silently:

```rust
// StoreError declares every ProtocolError variant, so this is checked.
protocol::connect(url, identity, partition)
    .await
    .forward_with::<StoreError, _>(|| format!("connecting to remote store at {url}"))?;
```

The turbofish is usually required: `?` will `From`-convert from any type, so the
target parameter is otherwise ambiguous (`E0283`). It can be omitted in tail
position, where the function's return type pins it.

`forward_any` drops that compile-time check. Variants the target declares are
still preserved; only unmatched ones collapse to `Internal`. Reach for it when
the source declares variants the call site cannot actually produce, so
satisfying `forward` would mean widening the target with unreachable variants:

```rust
// StateErrors declares 44 variants; this call can produce a handful, and
// SetError should not grow branch and lock errors to accommodate it.
state::State::deserialize(repository.clone(), revision)
    .await
    .forward_any::<SetError>("deserializing state")?;
```

Prefer narrowing the source where that is affordable — then `forward` applies
again and the guarantee is back.

### 3.3 Don't discard the originating trace

When you deliberately translate to a different discrete type, chain rather than
construct from nothing:

```rust
branch::resolve(repository.clone(), branch.as_str())
    .await
    .map_err(|err| {
        ResetError::BranchNotFound(
            BranchNotFound { branch: branch.clone() }
                .chain_err_from(err, "resolving branch"),
        )
    })?;
```

To collapse an error set to `Internal` on purpose, say so explicitly with
`Target::internal_with_context(err, "context")`, which keeps the source.

### 3.4 `.internal()` is a compile error on an error set

`.internal()` is for **foreign** errors only (`io::Error`, `ParseIntError`, and
the like). Calling it on an error set would silently collapse every handleable
variant into `Internal` and report FFI `-1`, so `InternalForbiddenOnErrorSets`
makes it a compile error:

```text
error[E0034]: multiple applicable items in scope
   |
   = note: candidate #1 is defined in an impl of the trait `InternalForbiddenOnErrorSets` ...
   = note: candidate #2 is defined in an impl of the trait `WrapInternal` ...
```

Use `.forward` or `.forward_any` instead. Do **not** take the compiler's
suggestion to disambiguate with `WrapInternal::internal(..)` — that reinstates
the bug, and a pre-commit hook rejects it.

The guard only fires while both traits are in scope, which is why the prelude
glob matters. On a `Traced<_>` the message is clearer, and names `chain_err`.

#### A false positive to know about

If the receiver's error type is left to inference, it is still an inference
variable at method-resolution time, both traits apply, and you get the same
`E0034` on code that is actually correct. `try_into()` is the usual way in:

```rust
// E0034, even though the error is TryFromSliceError, a foreign type.
let magic = u32::from_le_bytes(buffer[0..4].try_into().internal("short blob")?);

// Fixed by naming the type so resolution can see it.
let magic = u32::from_le_bytes(<[u8; 4]>::try_from(&buffer[0..4]).internal("short blob")?);
```

---

## 4. Panics and unwrap

**Never use `unwrap()`, `expect()`, or code that can panic in production code.** This is especially critical in `lore-server` where a panic can crash the entire server process.

```rust
// DON'T DO THIS
let value = map.get(key).unwrap();
let parsed: i32 = input.parse().expect("should be valid");

// DO THIS - propagate a typed error
let value = map.get(key).ok_or(MyError::from(NotFound))?;
let parsed: i32 = input.parse().internal("parsing the retry limit")?;
```

Acceptable uses of `unwrap()`:

- Tests (where panics are expected failure modes).
- Static initialization where failure is unrecoverable.

```rust
// Acceptable: regex is compile-time validated
static RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\d+$").unwrap()  // Infallible: regex is valid
});
```

---

## 5. Crate-specific patterns

### Error sets

- **lore-revision**, **lore** — errors reach the FFI boundary as their codes.
- **lore-server** — Uses `tracing`; errors become gRPC/HTTP status codes.
- **lore-aws** — AWS-specific errors with a generic type parameter.
- **lore-client**, **lore-credential**, **lore-storage**, **lore-telemetry**, **lore-transport**.

### lore-base

Holds the discrete `thiserror` types every set is built from. Defines no sets of its own.

### lore-error-set

The error framework itself. Provides `#[error_set]`, `Traced<E>`, `ChainError`, `Internal`, and `FfiError`. Not a consumer of `thiserror`.

### No custom error types

- **lore-proto**, **lore-macro**, **lore-notification**, **lore-hashicorp**, **lore-chaos-client**, **lore-capi**.

### anyhow usage

`anyhow` is allowed in **binaries only**, not libraries:

| Crate type | Error handling |
| --- | --- |
| Libraries (`lore-revision`, `lore-aws`, and others) | `#[error_set]` with typed errors |
| Binaries (`lore-server`, CLI tools) | `anyhow` allowed for convenience |

Libraries must expose typed errors so callers can match on specific error variants. Binaries are the end of the error chain and can use `anyhow` for simpler error aggregation.

---

## 6. Lore server errors

In lore-server gRPC handlers, use `warn_map_err`, `warn_error_to_status`, or `warn_mapped_error_status` when converting internal errors into a gRPC `Status`. All three log the original error at WARN level with additional structured fields, ensuring the cause and response are visible in our observability for investigation.

Prefer these helpers when the resulting gRPC status code is considered a server error as per the function `is_code_considered_server_error` (for example, an `Internal` status). These represent unexpected failures where observability over the original error matters.

Don't use them for expected, user-caused errors (for example, `NotFound`, `InvalidArgument`, `AlreadyExists`) where the status code alone is sufficient and WARN-level logging would be noise.

- **`warn_map_err`** — Use when you can chain directly with `?` on a `Result`.
- **`warn_error_to_status`** — Use when you already have the error value and need the `Status` before returning.
- **`warn_mapped_error_status`** — Use when you have already mapped the error to a `Status` (for example, inside a `map_err` closure where the mapping and logging steps must be done independently).

### Failed reads of the store

A server's repository contexts tell a failed read from content the store doesn't hold. Never answer or act on a failed read as if the record didn't exist ([ADR-00079](../decisions/00079-a-server-answers-a-failed-read-as-a-failure.md)).

- Look a record up through `found_or_status(read, absent)`: the status `absent` gives where the record doesn't exist, `RESOURCE_EXHAUSTED` where the store is overloaded, `CANCELLED` where the request was cancelled, and `INTERNAL`, with the cause logged, for any other failure.
- Where a call answers `INVALID_ARGUMENT` for a revision or metadata that a request names by its hash and the store doesn't hold, read the revision through `read_named_state`, and the metadata of a write through `read_current_metadata` and `read_proposed_metadata`. They answer the same for content of another kind. Such content reads as damaged, so on that failure they check it against its hashes, and answer `INTERNAL` where it is damaged.
- Answer a repository lookup that asks the authorizer through `repository_or_status`, which answers the same, but gives the caller no cause with `INTERNAL`: it can be the authorization service's answer about a repository the caller may not know of.
- Where the call goes on without the record, read it through `none_or_status(read, is_absent)`, which answers `None` where it doesn't exist and the same failures.
- In an HTTP handler, answer content that failed to read with `failed_read_response`: `404` where it doesn't exist, `503` where the store is overloaded, and `500` for any other failure.
- Read each record of a listing through `listed_record`, which also leaves out a damaged record, with a warning. It names the record that failed in the status and logs no failure, so that the listing logs one, not one for each record.
- After a write that can't be repeated, map every failure to `INTERNAL`, or answer OK without a value the write doesn't depend on: don't call `filter_slow_down()`, whose `RESOURCE_EXHAUSTED` a client retries.

In code a listing or a tree reads records through, the stores' reads among it, build the error of a record's content that was read and can't be used, such as a header with the wrong magic, with `lore_base::error::Damaged::internal("reason")`, not with `internal("reason")`. It's an internal error all the same, and `is_damaged` tells it from a read that failed. `is_damaged` counts `Oversized`, `NotSupported` and `InvalidNodeHierarchy` too, so don't answer one of them for a read that failed. A damaged file that holds many records, such as a bucket of the local mutable store, is a failed read: which records it held isn't known.

---

## 7. Best practices

1. **Never panic in production code** — Avoid `unwrap()`, `expect()`, and panic-inducing code.
2. **Use `#[error_set]`** for error types in libraries; `thiserror` remains only for the discrete types in `lore-base/src/error.rs`.
3. **Use anyhow only in binaries** — Libraries must have typed errors.
4. **Use `.forward`** to move an error between sets; it is checked at compile time.
5. **Use `.forward_any`** only when the source over-declares, and `.internal` only for foreign errors.
6. **Use tracing** in server code, Lore macros in library code.
7. **Don't discard originating error traces** — When constructing a new discrete error from a caught one, use `chain_err_from` (or `chain_err` if you've already destructured the variant) to carry the originating trace forward. Using `internal_with_context` is correct when collapsing to `Internal`; using `internal()` without context silently drops the source. Prefer `chain_err_from(source_err, "context")` over `Err(NewError { ... }.into())`.
