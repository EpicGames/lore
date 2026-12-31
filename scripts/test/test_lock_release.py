# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import logging
import os

import pytest

from error_types import LockInvalidPath
from lore import Lore
from lore_parsers import parse_jsonl

logger = logging.getLogger(__name__)


@pytest.mark.smoke
def test_lock_release(new_lore_repo):
    repo: Lore = new_lore_repo("LockRelease")
    paths = [
        "ignore.txt",
        "subdir_a/file_a.txt",
        "subdir_b/file_b.txt",
        "subdir_c/subdir/file_c.txt",
    ]
    for path in paths:
        repo.make_dirs(os.path.dirname(path))
        with repo.open_file(path, "w+b") as output_file:
            output_file.write(os.urandom(1024))

    with open(os.path.join(repo.path, repo.ignore_file()), "w") as output_file:
        output_file.writelines("ignore.txt")

    repo.stage(scan=True)
    repo.commit()
    repo.push()

    # Lock acquire
    assert (
        len(
            repo.lock_acquire(
                ["subdir_a/file_a.txt", "subdir_b/file_b.txt", "ignore.txt"]
            ).acquired
        )
        == 2
    )

    # Remove file from repository, commit and push
    repo.remove_file("subdir_b/file_b.txt")

    repo.stage(scan=True)
    repo.commit()
    repo.push()

    # Lock release
    assert len(repo.lock_release(["subdir_a/file_a.txt", "ignore.txt"]).released) == 1

    # Lock release on file removed from repository
    with pytest.raises(LockInvalidPath):
        repo.lock_release("subdir_b/file_b.txt")

    assert len(repo.lock_release("subdir_b/file_b.txt", force=True).released) == 1


@pytest.mark.smoke
def test_lock_release_beside_a_file_without_a_lock(new_lore_repo):
    """Against a server that doesn't serve causal locks, as the smoke server doesn't, a release that
    names a file without a lock releases the lock on the other and reports that one alone, whichever
    comes first, and one of files without a lock reports that it found none."""
    repo: Lore = new_lore_repo()
    paths = ["a.psd", "b.psd"]
    repo.write_commit_push("Art", {path: f"{path}\n" for path in paths})

    def release():
        output = repo.lock_release(paths, json=True)
        released = [event["path"] for event in parse_jsonl(output, "lockFileRelease")]
        found_none = [
            event["notFound"] for event in parse_jsonl(output, "lockFileReleaseBegin")
        ]
        return released, found_none

    for held in paths:
        repo.lock_acquire(held)
        assert release() == ([held], [0])
        assert repo.lock_query() == []

    assert release() == ([], [1])
