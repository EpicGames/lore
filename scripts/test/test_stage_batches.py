# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""How `Lore.write_commit_push` splits the files it stages into `lore stage` commands. These
tests start no lore process: the split is worked out before any command runs."""

import pytest

from lore import STAGE_ARGUMENTS_LENGTH, Lore

pytestmark = pytest.mark.smoke


def _repository(scratch_dir) -> Lore:
    """A repository wrapper at a scratch path, which no lore command has created."""
    return Lore(
        lore_executable_path="lore",
        path=str(scratch_dir("stage-batches")),
        name="stage-batches",
        base_env={},
        create_repo=False,
    )


def _length(repo: Lore, batch: list) -> int:
    """The characters the paths of `batch` take on a command line, as the split counts them."""
    return sum(len(repo._fix_path(path)) + 1 for path in batch)


def test_paths_past_the_limit_are_staged_in_batches_within_it(scratch_dir):
    """Paths whose joined length passes `STAGE_ARGUMENTS_LENGTH` come out in batches that each
    stay within it, every path exactly once and in order."""
    repo = _repository(scratch_dir)
    paths = [
        f"dir{index:03}/a_rather_long_file_name_{index:05}.txt" for index in range(600)
    ]
    assert _length(repo, paths) > 2 * STAGE_ARGUMENTS_LENGTH

    batches = repo._staged_together(paths)

    assert len(batches) > 2
    assert all(_length(repo, batch) <= STAGE_ARGUMENTS_LENGTH for batch in batches)
    assert [path for batch in batches for path in batch] == paths


def test_a_few_paths_are_staged_in_one_command(scratch_dir):
    """Paths whose joined length stays within the limit, as a test's few files do, come out in
    one batch, and no paths in none."""
    repo = _repository(scratch_dir)

    assert repo._staged_together(["a.txt", "dir/b.txt"]) == [["a.txt", "dir/b.txt"]]
    assert repo._staged_together([]) == []


def test_a_path_longer_than_the_limit_is_staged_alone(scratch_dir):
    """A path that alone passes the limit, which no split can shorten, comes out in a batch of
    its own, between the batches of the paths around it."""
    repo = _repository(scratch_dir)
    long_path = "d/" * STAGE_ARGUMENTS_LENGTH + "f.txt"

    batches = repo._staged_together(["a.txt", long_path, "b.txt"])

    assert batches == [["a.txt"], [long_path], ["b.txt"]]
