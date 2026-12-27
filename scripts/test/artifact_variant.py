# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Whether a Lore binary or library was built with `test-util`, read from the version slot
`lore-base/src/version.rs` compiles into every artifact, and the variable through which a run
says it runs artifacts built with it."""

import mmap

# `STAMP_MARKER` in `lore-base/src/version.rs`, which opens the version slot.
STAMP_MARKER = b"lore-build-version-slot/v1:8e41f"
# `TEST_UTIL_BUILD_MARK` in `lore-base/src/version.rs`, which follows the first byte, a NUL, of
# the build name field of an artifact built with `test-util` and never stamped.
TEST_UTIL_BUILD_MARK = b"built:test-util!"

# Set for a run of the smoke suite whose binaries and `liblore` a build with `test-util` wrote, so
# that the session ends as it starts unless the `lore`, `loreserver` and `liblore` it resolves were
# built with `test-util`, and the run requires `liblore`.
EXPECTS_TEST_UTIL = "LORE_SMOKE_EXPECTS_TEST_UTIL"


def built_with_test_util(path) -> bool:
    """Whether the artifact at `path` was built with `test-util` and never stamped."""
    with (
        open(path, "rb") as f,
        mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as data,
    ):
        return data.find(STAMP_MARKER + b"\0" + TEST_UTIL_BUILD_MARK) != -1


def lacks_test_util_mark(path) -> bool:
    """Whether the artifact at `path` is missing, empty, or wasn't built with `test-util`
    (`built_with_test_util`)."""
    try:
        return not built_with_test_util(path)
    except (OSError, ValueError):
        return True
