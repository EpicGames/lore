# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests for `artifact_variant.py`: which artifacts it reads as built with `test-util`."""

import re
from pathlib import Path

import pytest
from artifact_variant import (
    STAMP_MARKER,
    TEST_UTIL_BUILD_MARK,
    built_with_test_util,
    lacks_test_util_mark,
)

FIELD = 96


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("field", "with_test_util"),
    [
        (b"\0" + TEST_UTIL_BUILD_MARK + bytes(FIELD - 1 - len(TEST_UTIL_BUILD_MARK)), True),
        (bytes(FIELD), False),
        (b"1171" + bytes(FIELD - 4), False),
    ],
    ids=["built-with-test-util", "built-without", "stamped"],
)
def test_an_artifact_reads_as_built_with_test_util_by_its_version_slot(
    scratch_dir, field, with_test_util
):
    path = scratch_dir("artifact-variant", create=True) / "artifact"
    path.write_bytes(b"leading" + STAMP_MARKER + field + TEST_UTIL_BUILD_MARK + b"trailing")
    assert built_with_test_util(path) == with_test_util


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("contents", "lacks"),
    [
        (STAMP_MARKER + b"\0" + TEST_UTIL_BUILD_MARK, False),
        (STAMP_MARKER + bytes(FIELD), True),
        (b"", True),
        (None, True),
    ],
    ids=["built-with-test-util", "built-without", "empty", "missing"],
)
def test_an_artifact_lacks_the_mark_unless_built_with_test_util(
    scratch_dir, contents, lacks
):
    """A missing or empty artifact lacks the mark of `test-util`, as one built without it does,
    rather than failing the check."""
    path = scratch_dir("artifact-variant", create=True) / "artifact"
    if contents is not None:
        path.write_bytes(contents)
    assert lacks_test_util_mark(path) == lacks


@pytest.mark.smoke
def test_the_marks_are_those_lore_base_compiles_into_the_version_slot():
    root = Path(__file__).resolve().parents[2]
    version = (root / "lore-base" / "src" / "version.rs").read_text()
    constants = dict(re.findall(r'pub const (\w+): &\[u8; \d+\] = b"([^"]*)";', version))
    assert constants["STAMP_MARKER"].encode() == STAMP_MARKER
    assert constants["TEST_UTIL_BUILD_MARK"].encode() == TEST_UTIL_BUILD_MARK
