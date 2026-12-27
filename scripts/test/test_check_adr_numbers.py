# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests for `scripts/check-adr-numbers.sh`, run against scratch roots."""

import subprocess
from pathlib import Path

import pytest
from test_utils import symlink_or_skip

SCRIPT = Path(__file__).resolve().parents[1] / "check-adr-numbers.sh"
DECISIONS = "docs/developing/decisions"


def _make_root(scratch_dir, files: dict[str, list[str]]) -> Path:
    """A scratch root holding each directory of `files`, relative to the root,
    with the files listed for it."""
    root = scratch_dir("adr-root", create=True)
    for directory, names in files.items():
        (root / directory).mkdir(parents=True, exist_ok=True)
        for name in names:
            (root / directory / name).write_text("# Record\n")
    return root


def _check(*args) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["bash", str(SCRIPT), *map(str, args)],
        check=False,
        capture_output=True,
        text=True,
    )


@pytest.mark.smoke
def test_unique_numbers_pass_and_skip_what_is_not_a_record(scratch_dir):
    root = _make_root(
        scratch_dir,
        {
            DECISIONS: [
                "00001-first.md",
                "00002-second-record.md",
                "README.md",
                "adr-template.md",
                ".DS_Store",
            ],
            f"{DECISIONS}/assets": ["00001-not-a-record.md", "notes.txt"],
            "docs/.cache/decisions": ["notes.txt"],
        },
    )

    result = _check(root)

    assert result.returncode == 0, result.stderr
    assert result.stdout == f"ADR numbers: unique in {DECISIONS}\n"
    assert result.stderr == ""


@pytest.mark.smoke
def test_empty_directory_passes(scratch_dir):
    root = _make_root(scratch_dir, {DECISIONS: []})

    result = _check(root)

    assert result.returncode == 0, result.stderr


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("names", "number"),
    [
        (["00001-first.md", "00001-other.md", "00002-second.md"], "00001"),
        (["00003-a.md", "00003-b.md", "00003-c.md"], "00003"),
    ],
    ids=["two", "three"],
)
def test_shared_number_fails_naming_the_number_and_files(scratch_dir, names, number):
    root = _make_root(scratch_dir, {DECISIONS: names})

    result = _check(root)

    shared = ", ".join(
        f"{DECISIONS}/{name}" for name in names if name.startswith(number)
    )
    assert result.returncode == 1
    assert f"ERROR: ADR number {number} is shared by: {shared}\n" in result.stderr


@pytest.mark.smoke
@pytest.mark.parametrize(
    "name", ["0004-short-number.md", "00004-Upper.md", "notes.txt"]
)
def test_misnamed_file_fails_naming_it(scratch_dir, name):
    root = _make_root(scratch_dir, {DECISIONS: ["00001-first.md", name]})

    result = _check(root)

    assert result.returncode == 1
    assert (
        f"ERROR: {DECISIONS}/{name}: name does not match NNNNN-<slug>.md\n"
        in result.stderr
    )


@pytest.mark.smoke
def test_decisions_directory_in_another_docs_tree_is_checked(scratch_dir):
    other = "docs-other/area/decisions"
    root = _make_root(
        scratch_dir,
        {DECISIONS: ["00001-first.md"], other: ["00001-a.md", "00001-b.md"]},
    )

    result = _check(root)

    assert result.returncode == 1
    assert (
        f"ERROR: ADR number 00001 is shared by: {other}/00001-a.md, {other}/00001-b.md\n"
        in result.stderr
    )
    assert f"{DECISIONS}/00001-first.md" not in result.stderr


@pytest.mark.smoke
def test_missing_decisions_directory_is_an_error(scratch_dir):
    root = _make_root(scratch_dir, {"docs": []})

    result = _check(root)

    assert result.returncode == 2
    assert f"ERROR: {DECISIONS}: no such directory\n" in result.stderr


@pytest.mark.smoke
def test_docs_tree_that_is_a_symlink_is_checked(scratch_dir):
    root = _make_root(
        scratch_dir, {"real/developing/decisions": ["00001-a.md", "00001-b.md"]}
    )
    symlink_or_skip(root / "docs", "real")

    result = _check(root)

    assert result.returncode == 1
    assert "ERROR: ADR number 00001 is shared by: " in result.stderr


@pytest.mark.smoke
@pytest.mark.parametrize(
    "args",
    [
        lambda root: [root / "missing"],
        lambda root: [""],
        lambda root: [root, root],
    ],
    ids=["missing-root", "empty-root", "two-roots"],
)
def test_unusable_root_is_an_error(scratch_dir, args):
    root = _make_root(scratch_dir, {DECISIONS: ["00001-first.md"]})

    result = _check(*args(root))

    assert result.returncode == 2
