# Set up, build and test Lore

How to set up a development environment for Lore, build it, run its tests and checks, and sign off commits. What a contribution must meet to be accepted is in [`CONTRIBUTING.md`](https://github.com/EpicGames/lore/blob/main/CONTRIBUTING.md).

## Install prerequisites

- **Rust**: install with [rustup](https://rustup.rs/). Lore needs the stable toolchain, and nightly for formatting.
- **Python 3.13 or 3.14**: needed for the smoke tests, with [uv](https://github.com/astral-sh/uv) for dependencies.

Install the Rust toolchains:

```sh
rustup toolchain install stable
rustup toolchain install nightly
```

Optionally, install [pre-commit](https://pre-commit.com/) to run the format and lint checks on each commit. CI runs the same checks, so this is a convenience:

```sh
uv tool install pre-commit
pre-commit install
```

## Build

`dev.py` in the repository's root is the entry point for building and testing. Each subcommand prints the command it runs and passes the arguments after it on (`check` takes none); `python3 dev.py --help` lists them, and [Build profile](code-standards/running-tests.md#build-profile) in `running-tests.md` says what each runs. On Windows, run `python dev.py`.

```sh
python3 dev.py build
```

It runs `python3 scripts/lore-crate-flags/cargo.py build`, which builds the workspace on the `dev` profile with its crates compiled through a compiler wrapper, the fastest way to build them. A plain `cargo build` builds the workspace without the wrapper, more slowly.

`python3 dev.py build -p lore-capi` builds the C library, `liblore.so` and `liblore.a`, and its header `lore.h`. Building only the `lore` crate, the CLI or the server doesn't build it.

`python3 dev.py build` and `cargo build` build with the `dev` profile, which tests and local builds use. It optimizes the code and keeps debug assertions, and compiles incrementally and without link-time optimization, to keep a rebuild after an edit short, and its code runs slower than a published release's. `cargo build --release` builds the shipped binaries, as published releases are built, with the `release` profile: it optimizes across the whole program, aborts on a panic and has no debug assertions, and it takes much longer and more memory to build. Develop and test on `dev`. An integer overflow panics in a `dev` build and wraps in a `release` build.

Where a build keeps its debug information depends on the platform and the profile. `cargo build` and `cargo test` use the `dev` profile, and `--release` the `release` profile:

- On Linux, a `dev` build keeps part of it in `.dwo` files in the target directory. Where they can't be read, as on another machine or after `cargo clean`, a stack trace shows file and line but not inlined frames. Each incremental build adds the `.dwo` files of the code it compiles and removes none, so the target directory grows until `cargo clean`.
- On macOS, a `dev` build keeps it in the object files in the target directory and makes no `.dSYM` bundle. Without them, a stack trace shows no file and line.
- On Windows, every build keeps it in `.pdb` files.
- A `release` build keeps all of it in the binary on Linux. On macOS, a `release` build has debug information, a `.dSYM` bundle for profiling, only when you build it with `--config 'profile.release.split-debuginfo="packed"'`.

### Stamp a build version

A build reports its version as `<package version>+local`. No build compiles a per-build version in, so a changing build number never invalidates the build cache. To give finished artifacts a build version, stamp them after building and before signing:

```sh
cargo run -p lore-base --bin lore-stamp -- --build <name> \
    target/release/lore target/release/loreserver \
    target/release/liblore.so target/release/liblore.a
```

Each binary and library then reports `<package version>+<name>`. `lore-stamp` writes only the name, so each file reports the package version it was built with. `scripts/stamp-artifacts.sh` stamps the number of the revision the working tree is at, into the files it's given or, given none, into every artifact of a full release build. The build name is limited to letters, digits, and ``!#$%&'*+-.^_`|~``. `lore-stamp` writes no file unless every file holds exactly one version slot, and a stamped file can be stamped again. On macOS the library is `liblore.dylib`; on Windows the files are `lore.exe`, `loreserver.exe`, `lore.dll`, and `lore.lib`. Stamp macOS artifacts on macOS, where `lore-stamp` signs ad-hoc again each file the linker signed ad-hoc and refuses a file signed with an identity.

## Run the tests

Build and run the tests on the `dev` profile. One build serves the unit tests and the smoke tests: the unit tests' build, then `cargo smoke-binaries`, which builds the `lore` and `loreserver` binaries and `liblore` with the same features, test hooks included, and reuses everything the first compiled. `python3 dev.py test` runs `python3 scripts/build-both.py --unit --smoke`, which runs both builds, then the unit suite and the smoke suite:

```sh
python3 dev.py test
```

Each suite also runs on its own, and the smoke suite's command runs the build both suites share. The smoke tests run the binaries in `debug` in the target directory, `target` unless `CARGO_TARGET_DIR` names another, and take their options after `--`:

```sh
python3 dev.py unit    # python3 scripts/lore-crate-flags/cargo.py unit
python3 dev.py smoke   # python3 scripts/build-both.py --smoke
```

`cargo unit` builds the tests as `cargo test` does and runs the test binaries in parallel. `cargo test` runs the same tests, one binary after another. `python3 scripts/lore-crate-flags/cargo.py` runs the cargo command after it with the workspace's crates compiled through a compiler wrapper, the fastest way to build them, as `scripts/build-both.py` builds them; [The fastest `dev` builds](code-standards/running-tests.md#the-fastest-dev-builds) in `running-tests.md` describes it.

The SWFS smoke tests run on Windows and need the EpicVFS driver, which isn't publicly available. Without it, skip them:

```sh
python3 dev.py smoke -- -m "smoke and not slow and not swfs"
```

`scripts/build-both.py` checks that the binaries and `liblore` it runs the smoke suite on were built with `test-util`. The binaries of a plain `cargo build`, which have no test hooks, serve too, run with `uv run pytest scripts/test/` outside that check: a plain `cargo build` writes them to `target/debug` as well, and on Linux links `liblore` again over the other variant's, so the `liblore` there is that of the build that ran last.

The tests of `lore-client` and `lore-server` are the packages `lore-client-tests` and `lore-server-tests`: run them with `python3 scripts/lore-crate-flags/cargo.py test -p lore-client-tests` or `-p lore-server-tests`.

[`running-tests.md`](code-standards/running-tests.md) describes the two builds, how to run one test and the other ways to run the tests. [`testing.md`](code-standards/testing.md) describes what a change must test.

## Run the format and lint checks

CI runs these checks, and they must pass before a pull request merges. `python3 dev.py fmt` formats the workspace with `cargo +nightly fmt --all`, and `python3 dev.py check` runs the format check, the lint and the check of the feature sections below, each whether or not one before it failed, and fails where one fails:

```sh
python3 dev.py fmt     # cargo +nightly fmt --all
python3 dev.py check   # cargo +nightly fmt --all -- --check
                       # python3 scripts/lore-crate-flags/cargo.py clippy --all-targets \
                       #   --config 'build.warnings="deny"' -- -D warnings --no-deps
                       # python3 scripts/workspace-hack/generate.py --check
```

After changing a dependency or a feature in a `Cargo.toml`, or updating `Cargo.lock`, regenerate the feature sections the crates' manifests end with, and check them. The generator runs on x86-64 Linux only, since the sections are for that platform. [`running-tests.md`](code-standards/running-tests.md#one-feature-set-for-every-command) describes what they do:

```sh
python3 scripts/workspace-hack/generate.py
python3 scripts/workspace-hack/generate.py --check
```

For a change to docs, run the three doc linters. The [doc-standards tooling guide](doc-standards/tools/README.md) covers installing and configuring them:

```sh
vale <file>                   # Lore house style
npx markdownlint-cli2 <file>  # Markdown formatting
lychee --config docs/developing/doc-standards/tools/lychee/lychee.toml docs/
# Run lychee across the whole tree, not only changed files: a moved or
# renamed page can break links in docs you didn't touch.
```

## Sign off commits

Every commit carries a `Signed-off-by:` line, as [`CONTRIBUTING.md`](https://github.com/EpicGames/lore/blob/main/CONTRIBUTING.md#dco-sign-off) requires. Add it with `-s`:

```sh
git commit -s -m "Your commit message"
```

This appends:

```text
Signed-off-by: Your Name <you@example.com>
```

## See also

- [`testing.md`](code-standards/testing.md): what a change must test, and how to write the tests.
- [`running-tests.md`](code-standards/running-tests.md): how to build, and the ways to run the tests.
- [`CONTRIBUTING.md`](https://github.com/EpicGames/lore/blob/main/CONTRIBUTING.md): what a contribution must meet to be accepted.
