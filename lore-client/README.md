# Lore CLI

`lore-client` holds the `lore` binary, the Lore CLI, and the `lore_client` library it's built
from.

## Building

```bash
python3 scripts/lore-crate-flags/cargo.py build --release -p lore-client --bin lore
```

## Running Tests

The crate's tests are the package `lore-client-tests`, in `tests/`, so that a test build never
builds the `lore` binary the smoke tests run. `cargo test -p lore-client` runs none of them.
Run these from the repository's root: `scripts/lore-crate-flags/cargo.py` builds through the
compiler wrapper, as [testing.md](../docs/developing/code-standards/testing.md) describes.

```bash
# All tests
python3 scripts/lore-crate-flags/cargo.py test --release -p lore-client-tests

# One test binary, or the tests a name matches
python3 scripts/lore-crate-flags/cargo.py test --release -p lore-client-tests --test unit commands::

# The tests against the client built with Oodle
python3 scripts/lore-crate-flags/cargo.py test --release -p lore-client-tests --features oodle
```

The smoke tests in `scripts/test/` run the `lore` binary; see
[testing.md](../docs/developing/code-standards/testing.md) for how to build and run them.
