# Lore testing standards

What a change tests, and how to write Rust and smoke tests. [Building and running tests](running-tests.md) covers the build profile, the commands, and the suites run by hand.

## Overview

| Type | Location | Framework | Purpose |
| --- | --- | --- | --- |
| **Unit tests** | `tests/unit/` in each crate | Rust/Tokio | Module-level testing |
| **Standalone tests** | `tests/standalone/` in each crate | Rust/Tokio | Tests that need a process of their own |
| **Smoke tests** | `scripts/test/` | Python/pytest | CLI and server testing |

---

## 1. Target risk at the cheapest tier that can find the fault

Test effort follows risk, not line count. Business logic earns the most tests: session state, ordering guarantees, allocation and placement decisions. Plumbing and trivial code earn few or none. A test that restates the implementation costs maintenance and finds nothing.

- **Edge cases, variants, boundaries and error paths → unit tests.** They're cheap, so be exhaustive.
- **Happy paths only → smoke tests, which run the real binaries.** Only they show that the code works wired to a real dependency and assembled into the shipped binary.

Assert on outcomes, not on wording: check `Ok` or `Err` and the error variant, never a substring of the message.

### What a change tests

A change must come with its tests. Write them with the code, not after review.

- **A fix must carry a test that fails without it.** Reproduce the defect in a unit test, or in a smoke test when it shows only across the binaries.
- **Each behavior a change adds or changes must have a test.** In business logic, that includes each new branch, limit and error path. Trivial code needs none.
- **Confirm each new test fails without its change.** A test that passes either way gives no assurance.
- **Test each variant the change reaches.** Where code dispatches over filesystem providers (`StaticDispatchInstanceOperation::Os` and `Swfs`), stores or platforms, test each variant the change touches. Where a variant can't run in the suite, say which and why in the change's description.
- **Test a bound the code relies on past its limit.** Give a limit on memory, concurrency or batch size more input than the limit, and check that it holds.
- **Extend the existing harness.** Build on the fixtures the test's binary already has, such as `test_store_create`, `TestOperation`, `new_lore_repo` and `scratch_dir`, rather than a setup of your own. Put a fixture a second test needs beside the others.

---

## 2. Rust unit tests

Put unit tests in the crate's `tests/unit/` directory, not in inline `#[cfg(test)]` modules. Cargo builds the directory as one test binary that links the library like any other user of it:

```text
lore-telemetry/
├── Cargo.toml              # [lib] test = false
├── src/
│   └── observe.rs
└── tests/
    └── unit/
        ├── main.rs         # mod observe; mod user_agent_filter;
        ├── observe.rs
        └── user_agent_filter.rs
```

```rust
// tests/unit/observe.rs
use lore_telemetry::observe::ObserveResult;

#[tokio::test]
async fn can_observe_success_no_callback() {
    // test code
}
```

An inline module makes cargo compile the whole crate a second time, into an executable the build cache can't store. Tests in `tests/unit/` use the library build every other crate shares.

Set `[lib] test = false` in the crate's `Cargo.toml` once no inline test is left, or cargo still compiles the crate a second time. The setting covers the whole crate, so move all its inline modules together. Move a crate that still has them when you next work on it.

### One binary, unless a test needs its own process

All tests of a unit test binary share one process. Put a test in the crate's `tests/standalone/` binary only when it needs a process of its own: it changes process-wide state other tests would observe, or exercises process-level behavior such as the library's shutdown. Keep these few.

- Start the test with `lore_base::own_process!()`, which runs it alone in a child process and passes or fails as the child does. Put it after `lore_fuse::skip_without_fuse!()` in a test that mounts FUSE. A test that returns a value names it, as in `own_process!(Ok(()))`. The macro isn't for a `#[should_panic]` test.
- Give each concern a module, and say in the module's documentation what process-wide state or behavior its tests need the process for.
- Every process of the binary runs its constructors. A `#[ctor::ctor]` that sets process-wide state for one module's tests returns at once unless `lore_base::test_util::own_process::runs_test_of(module_path!())` says the process runs one of them.
- A test that starts the binary again to run another test names it with `own_process::test_in(module_path!(), "<test>")`.

`lore-integration-tests` keeps such tests in its one test target, `integration` ([ADR-00065](../decisions/00065-tests-that-need-their-own-process-share-one-binary-per-crate.md)). A test that needs its binary built differently is a binary of its own, as `lore-server-tests`' `rpmalloc_thp` is.

Don't add a file directly to `tests/`: each is another binary to compile and link, and none of that is cached. Put a fixture several modules share in `tests/support/`, and declare it once in each root that needs it.

### A large crate splits `tests/unit/` into several binaries

Split `tests/unit/` along module lines, into binaries of about equal compile cost, when a crate's unit test binary bounds the cold test build, or the rebuild after an edit of one of its tests. `lore-revision` and `lore` do. Each binary is a `[[test]]` with its root beside `main.rs`, the root of `unit`.

The table `scripts/unit-test-roots/<crate>.json` names the modules each binary holds, and `generate.py` writes the roots and the `[[test]]` entries from it. The check, which the pre-commit hook runs, fails where a test is in two roots or in none:

```bash
python3 scripts/unit-test-roots/generate.py lore-revision
python3 scripts/unit-test-roots/generate.py lore-revision --check
```

- Put a new test in a module a binary already holds. Declare a new module in its parent's file, or in the table where the parent has none, and write the roots again.
- A module whose children are in other binaries declares only the children no other binary holds, as `lore-revision`'s `revision.rs` does.
- Put a fixture that several binaries use in a `fixture` child module of the module that holds it, which re-exports it (`pub(crate) use fixture::*;`), and list it among the table's helpers. A helper allows its dead code.
- Put process-wide setup, such as the `#[ctor::ctor]` that gives the tests a global directory of their own, in a module every root declares.
- A binary the table marks `by_hand` gets `test = false`: `cargo test` and `cargo unit` build and run it only when `--test` names it.

Each binary compiles again the generic code its tests reach, so a split pays only where the binaries reach different code. Before choosing a binary count, measure each with `scripts/unit-test-roots/sweep.py`: the cold build of the crate's unit test binaries and the rebuild after an edit of one test, both [through the compiler wrapper](running-tests.md#the-fastest-dev-builds), at the build job counts developers and CI use.

### A crate that holds a smoke binary keeps its tests in a package of their own

Cargo builds a package's binaries along with its integration tests, with the tests' features. So the tests of `lore-client`, which holds `lore`, and of `lore-server`, which holds `loreserver`, are packages of their own: `lore-client-tests` in `lore-client/tests/` and `lore-server-tests` in `lore-server/tests/` ([ADR-00067](../decisions/00067-the-tests-of-a-crate-that-holds-a-smoke-binary-are-a-package-of-their-own.md)). A crate that comes to hold a binary the smoke tests run moves its tests the same way, and sets `autotests = false`.

- Name the test package to run them. `cargo test -p lore-client` and `cargo test -p lore-server` run none.
- A test's working directory and `CARGO_MANIFEST_DIR` are its package's, one level below its crate's.
- Each test package forwards `oodle` to its crate: `cargo test -p lore-server-tests --features oodle`.
- Declare a test that needs a feature of its crate through a macro the crate exports with `test-util`, as `lore_server::cfg_oodle!` does, not under a `cfg` of the test package. Such a `cfg` drops the test without failing when another package turned the feature on.
- `lore-server` has no dev-dependencies, so its examples build without `test-util`. An example that needs a test hook turns it on through a feature of its own that it requires, as `quic-peer-bench` does. `lore-server-tests` turns that feature on, so workspace test and clippy runs build the example.
- `lore-server-tests` splits `tests/unit/` into `unit_grpc` (`unit/main_grpc.rs`), the tests of `grpc`, and `unit` (`unit/main.rs`), the rest. A shared fixture goes in a `fixture` child module, as above, which the other binary's root declares alone. A helper both declare allows dead code. The `#[ctor::ctor]` both run is in `server_policies.rs`.

### Test helpers

Put helpers that only the crate's own tests use in `tests/unit/`, as modules beside the tests: mocks, factories, fixtures. Their dependencies go in `[dev-dependencies]`. A `mockall::mock!` of a public trait works there.

Two kinds live in the library instead, behind the crate's `test-util` feature: helpers that other crates' tests use, such as `lore_base::test_util::TempDir`, and a test double that library code names itself, such as the type behind a variant of a closed enum (`lore_revision::fs::filesystem_provider::test_util::TestOperation`).

### When a test needs something private

Look for the public way first: a trait method, a constructor, a re-export. A test that needs private access often checks an implementation detail.

Otherwise make the item public for tests only, behind the crate's `test-util` feature, and enable the feature from the crate's own dev-dependencies, or, for `lore-client` and `lore-server`, from those of their test packages. Don't make an item `pub` unconditionally for a test: it becomes API other crates can reach, and the compiler stops reporting it once it falls out of use.

```toml
[dependencies]
lore-macro = { workspace = true }

[features]
test-util = []

[dev-dependencies]
lore-foo = { workspace = true, features = ["test-util"] }
```

**To widen an item, mark it with `#[lore_macro::test_pub]`.** With `test-util` the item and a struct's fields are `pub`. Without it the item is as written. It applies to functions, methods, structs, enums, constants, `static` items, type aliases and traits. Put it first among the item's attributes, above any `#[derive]`:

```rust
// lore-storage/src/local/immutable_store/info.rs
#[lore_macro::test_pub]
const INFO_MAGIC: u32 = u32::from_le_bytes(*b"IS_I");

#[lore_macro::test_pub]
#[repr(C)]
#[derive(Debug, IntoBytes, FromBytes, Immutable)]
pub struct ImmutableStoreInfo {
    magic: u32,
    version: u32,
    pub next_group_index_to_migrate_oodle: i32,
}
```

**For read access or a wrapper, add one gated `test_util` child module** beside the private items. It sees its parent's private items, and holds the accessors, constructors and wrappers:

```rust
// lore-credential/src/token_store.rs
#[cfg(feature = "test-util")]
pub mod test_util {
    use super::IdentityToken;
    use super::TokenStoreError;

    impl IdentityToken {
        pub fn user_id(&self) -> &str {
            &self.user_id
        }
    }

    pub fn seal_token(key: &[u8], user_token: &str) -> Result<String, TokenStoreError> {
        super::seal_token(key, user_token)
    }
}
```

**To make a private module public, switch its declaration.** The attribute doesn't apply to a module declared in its own file. A module that already has a `cfg` keeps it in both declarations:

```rust
#[cfg(not(feature = "test-util"))]
mod internals;
#[cfg(feature = "test-util")]
pub mod internals;

#[cfg(all(feature = "oodle", not(feature = "test-util")))]
mod oodle_migration;
#[cfg(all(feature = "oodle", feature = "test-util"))]
pub mod oodle_migration;
```

`cfg(test)` is set only when cargo compiles the crate itself as a test, so a `#[cfg(test)]` item in library code isn't there for `tests/unit/`. When moving inline tests out, change each one to `feature = "test-util"`.

Used this way, the feature adds access to code that already exists and nothing else. The one addition is a test point: a crate may stop or fail its own code at one, so that its race tests run in every unit run. Make it a call under `#[cfg(feature = "test-util")]` that returns at once unless a test armed it, as lore-storage's `park_packfile_write` and lore-revision's `test_util::BranchStep` do. Put the scheduling points of the State's node operations under `state-stress` instead.

#### Test points stay inert unless a test arms them

The shipped binaries never carry `test-util`. The binaries a local build gives the smoke suite do ([One build for both suites](running-tests.md#one-build-for-both-suites)), so with nothing armed they must do what a build without it does. With nothing armed, an item behind `test-util`:

- reads no environment variable, file or setting, and changes no default, constant, limit, log line or metric.
- takes no lock and does no read-modify-write. It checks what tests armed with one atomic load, or one read of a thread-local or task-local, and returns. Two costs are accepted where they change no result: the one registration per thread of a thread-local that has a destructor, and the work of a dependency's test feature, such as the clock lock of tokio's `test-util`.
- keeps no record that grows. A counter or log counts only what a test asked it to, such as the directories the test names before it acts.
- doesn't replace a type the code runs with, such as a client with its mock.

Keep a crate's `test-util` thread-locals behind one thread-local, made only when a test arms or reads a test point, and its task-locals behind one task-local. A process that loads `liblore` after it starts has little room for the library's thread-local storage, and `test_liblore_tls.py` fails where the storage exceeds its budget.

A test point in a `lore` command or service a test starts can be armed only from outside it. The one such point is `LORE_TEST_EXTERNAL_ROOT_ON_TMPFS`, a narrow exception to the first rule: a build with `lore-base`'s `test-util` reads this variable only where it is about to refuse a tmpfs as the volume of the external root, and accepts the tmpfs where the variable is set. No other path reads it, no other refused file system passes, and with it unset the refusal is that of the shipped binaries.

A check that tests rely on without arming it, such as the store lock's count of the operations a span covers, runs only in a process that called `lore_base::test_util::arm_test_checks`. Making a `TempDir` or `TempFile` calls it. A process a test starts that makes neither calls it as it starts.

### Awaiting `lore`'s dispatch and the service's run

A test binary compiles again every future it awaits, spawns or blocks on, and every future those await inline, down to the first one boxed as `dyn Future` behind a function that's neither generic nor inlined. In a test of `lore`, take these futures in their boxed form, from the `test_util` module beside each:

| Future | Boxed form | Reaches |
| --- | --- | --- |
| `lore::call_delegation::dispatch_command` | `lore::call_delegation::test_util::dispatch_command_boxed` | The relay to the Lore service and every command's handler |
| `lore::remote::message::MessageToServer::invoke` | `lore::remote::message::test_util::invoke_boxed` | Every command's handler |
| `lore::service::run` | `lore::service::test_util::run` | The service's start-up and shutdown |
| `lore::service::set_external_directory_until` | `lore::service::test_util::set_external_directory_until` | The move of the external directories, generic over its termination |

---

## 3. Rust async tests

**Frameworks:** `tokio`, `mockall`, `async-trait`

In `lore-revision` and the crates that depend on it, run the body of every async test in `LORE_CONTEXT.scope()` when the code it reaches relies on its caller to set `LORE_CONTEXT`. The code then has the execution context it has in production. Other crates can't build that context, since `lore-revision` defines its type.

```rust
#[tokio::test]
async fn test_example() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            // test code
        })
        .await;
}
```

**Key files:**

- `lore-revision/tests/support/helper.rs`: `test_store_create()`, `setup_test_execution()`, `in_place()`
- `lore-integration-tests/`: tests against real infrastructure, without mocking, behind the `integration_tests` feature. Put a test that needs an external dependency behind a feature.

### A test awaits its body in its own task

In a `lore-revision` unit test, pass the scoped body to `in_place` and await the future it returns, in the test's own task. A helper that runs a test's body does the same, and doesn't require the body to be `Send` or `'static`. Don't spawn the body: at every spawn the compiler must prove its whole future `Send`, which for a merge, a branch switch or a commit is most of the cost of checking the crate's tests. `in_place` boxes the body, which keeps the awaiting future within clippy's `large_futures` limit.

Spawn a body and await its handle only to test the spawn itself. Tasks that a body runs beside it, such as racing operations, are still spawned ([ADR-00071](../decisions/00071-a-test-awaits-its-body-in-its-own-task.md)).

### Test independence

Tests MUST be independent and isolated. Don't use `#[serial]`, which indicates shared mutable state, except for a resource of the machine, such as a driver's mount, and don't rely on another test running first. Instead:

1. Create fixtures and state per test, as `test_store_create()` does.
2. Use unique identifiers, such as random repository names or unique temp directories.
3. Mock shared resources.

### Scratch space on disk

Ask for scratch space on disk only through `lore_base::test_util::TempDir`, or `TempFile` for a single file. Both are behind lore-base's `test-util` feature:

```toml
[dev-dependencies]
lore-base = { workspace = true, features = ["test-util"] }
```

```rust
let dir = TempDir::new("my-test-");       // <temp>/my-test-A1b2C3d4
std::fs::write(dir.child("data.bin"), b"...").expect("write");

let file = TempFile::with_contents("my-test-", b"payload");
some_api(file.path());
```

A random suffix keeps two tests or two runs apart, and `Drop` removes the directory whether the test passes or fails.

- **Don't** build a path under `std::env::temp_dir()` by hand, and **don't** remove a directory on the last line of a test body, which a failing assertion never reaches.
- **Don't** add `tempfile` to a crate other than `lore-base`. It doesn't honor `LORE_KEEP_TEST_DATA`.
- **Return the guard, never a path derived from it.** A helper that returns `temp.path().to_path_buf()` deletes the directory as it returns:

```rust
fn fixture() -> (TempDir, PathBuf) { ... }   // correct
fn fixture() -> PathBuf { ... }              // deletes the directory on return
```

- **Give the prefix the test's name** where several tests in a module would share it. `LORE_KEEP_TEST_DATA=1` keeps the directories, and only the prefix identifies one afterward.

A test that needs holes, file cloning, resource forks or APFS itself takes its directory from `TempDir::on_disk`, which uses the temp directory unless `LORE_TEST_DISK_DIR` names another. Set the variable to a directory on a normal disk, outside any Lore working tree, for a run whose temp directory is on a tmpfs, which on macOS has none of them.

`lore-revision`'s shared fixtures, such as `test_repository_create` and `committed_repository`, keep a repository's stores in memory, and its working tree and `.lore` directory on disk. `LORE_TEST_STORES_ON_DISK=1` puts the stores on disk too. No CI run sets it, so run `LORE_TEST_STORES_ON_DISK=1 python3 dev.py unit` by hand to cover the on-disk store path. A test that can't run on those stores passes its own through `test_repository_create_over_stores`, whose documentation gives the reasons.

A test that moves the external root needs its global directory and its targets on one volume, outside any Lore working tree, on a file system the move reads as local and durable. Get them from `verified_temp_dir` in `lore-revision/tests/support/helper.rs`, or with the `verified_volume` marker in a smoke test. Where pytest's base temp directory is on a tmpfs, a smoke test with the marker stays there if the binaries carry `test-util`: the harness sets `LORE_TEST_EXTERNAL_ROOT_ON_TMPFS` for it. With other binaries, or with `verified_volume(on_tmpfs=False)`, it gets a directory on another disk. `lore_io::test_util::verified_scratch_base` documents where they go and what qualifies. The Rust tests trust that base, so a test of the locality check, or of the rules on a new root's parent and access, uses a path outside it: `/dev/shm`, or a `TempDir` whose access the test sets.

### Polling for async state

Poll for a condition instead of sleeping. A fixed sleep is flaky on slow CI and wasteful on a fast machine, and its failure doesn't say whether the wait was too short or the code is broken.

```rust
// BAD
sleep(Duration::from_millis(500)).await;
// GOOD
wait_for_condition(|| async { manager.session_count() == 2 }, Duration::from_secs(5))
    .await
    .expect("sessions should appear within 5 seconds");
```

Use a fixed sleep only for time-based behavior such as TTL expiry, or for a pause under 20 ms that gives a spawned task time to start.

### Tests that mount a VFS

- **FUSE.** Declare the test in a module named `needs_fuse`, in one of the packages `lore_fuse::test_support::FUSE_TEST_PACKAGES` names, and start it with `lore_fuse::skip_without_fuse!()`, which panics in a test declared anywhere else. CI selects these tests with the filter `needs_fuse::`. A test that writes through a shared mapping of a mount its own process serves writes from a child process: in its own, a `fork` elsewhere in the process can deadlock the write.
- **SWFS.** Return at once when `LORE_TEST_NO_SWFS` is set, before mounting, and take `#[serial_test::serial(swfs_mount)]`, so that the binary's tests mount one at a time.

---

## 4. Smoke tests (`scripts/test/`)

**Framework:** pytest

**Requirement:** All Lore CLI commands must have smoke test coverage. When adding a new command, add corresponding tests to `scripts/test/`.

```python
@pytest.mark.smoke
def test_commit(new_lore_repo):
    repo: Lore = new_lore_repo()
    repo.stage(offline=True)
    repo.commit("Test commit", offline=True)
    repo.push()
```

Pass `offline=True` to operations that don't need the server.

### Key files

| File | Purpose |
| --- | --- |
| `conftest.py` | Fixtures and server management |
| `lore.py` | `Lore` wrapper class for the CLI |
| `error_types.py` | Exception mapping from CLI output |
| `lore_ffi.py` | The driver process that loads `liblore` for a test of the C API. Don't load the library in pytest's process. |

### Fixtures

- `new_lore_repo`: creates a new test repository.
- `scratch_dir`: hands out a path beside the repositories for the test to create something at, such as a shared store, a path to clone into or a moved instance.
- `lore_executable_path`: the path to the Lore client binary.
- `auto_lore_local_server`: starts the server for the session.

### Test data is removed as the run goes

A full run writes about ten gigabytes, so each fixture removes what it handed out when its test ends, passed or failed. A sweep at the end of the session removes what those cleanups couldn't. Removal never fails a test.

**A test that creates files outside its repository must take `scratch_dir` and create them at a path it hands out.** Anything written straight to `tmp_path_factory.getbasetemp()` stays on disk until the session's sweep.

To investigate a failure, pass `--keep-test-data`.

### pytest markers

| Marker | Description |
| --- | --- |
| `@pytest.mark.smoke` | Smoke tests for basic functionality. Mark every test a smoke run should include. |
| `@pytest.mark.swfs` | Tests that need the [EpicVFS driver](running-tests.md#running-the-swfs-tests) |
| `@pytest.mark.slow` | Tests that take about 20 seconds or more on a CI runner. `dev.py smoke` and `dev.py test` leave them out ([Running the smoke suite](running-tests.md#running-the-smoke-suite)). In a run on xdist workers (`-n`) they start first, with the xdist groups that hold one. |
| `@pytest.mark.xdist_group(name)` | Tests that share a server, a service socket or a rig, which run on one worker. A test with several of these marks is in the group their names make, sorted and joined with `_`. A group that ran on more than one worker fails the run. |
| `@pytest.mark.disable_auto_server` | Tests that need the `--disable-auto-server` option |
| `@pytest.mark.verified_volume(on_tmpfs=True)` | Tests that move the external root ([Scratch space on disk](#scratch-space-on-disk)). `on_tmpfs=False` keeps the test off a tmpfs. |
| `@pytest.mark.runs_in_process(reason)` | Tests whose commands stay in their own process in a run [through one service](running-tests.md#running-every-test-through-one-service) |
| `@pytest.mark.own_vfs("<why>")` | Tests that can't run [over a virtual instance](running-tests.md#running-every-test-over-virtual-instances), and keep the VFS they name or none. The reason names what the test does that a virtual instance doesn't: it links or layers a repository, deletes or moves an instance's directory, reads the store in a repository's own `.lore`, or asserts what a plain status reports of an ordinary working tree. |
