# Lore CLI

`lore-client` holds the `lore` binary, the Lore CLI, and the `lore_client` library it's built
from.

## Building

```bash
cargo build --release -p lore-client --bin lore
```

## Running Tests

The crate's tests are the package `lore-client-tests`, in `tests/`, so that a test build never
builds the `lore` binary the smoke tests run. `cargo test -p lore-client` runs none of them.

```bash
# All tests
cargo test --release -p lore-client-tests

# One test binary, or the tests a name matches
cargo test --release -p lore-client-tests --test unit commands::

# The tests against the client built with Oodle
cargo test --release -p lore-client-tests --features oodle
```

The smoke tests in `scripts/test/` run the `lore` binary; see
[testing.md](../docs/developing/code-standards/testing.md) for how to build and run them.
