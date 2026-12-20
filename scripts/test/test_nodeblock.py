# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import logging
import os
import random

import pytest

from lore import Lore

logger = logging.getLogger(__name__)


def _write_random(repo: Lore, path: str) -> None:
    """Write 16 random bytes at the start of `path`, creating it where missing. Every file of the
    test holds 16 bytes, so this replaces an existing file's content whole. The file is written
    over in place: XFS, and ext4 with `auto_da_alloc`, start writing back a file that is truncated
    and written again as it is closed."""
    flags = os.O_WRONLY | os.O_CREAT | getattr(os, "O_BINARY", 0)
    descriptor = os.open(repo._fix_path(path), flags, 0o666)
    try:
        os.write(descriptor, os.urandom(16))
    finally:
        os.close(descriptor)


@pytest.mark.slow
def test_nodeblock(new_lore_repo):
    repo: Lore = new_lore_repo()
    for i in range(10):
        logger.info("Pass " + str(i + 1) + "/10")

        first_dir = "dir_" + str(i)
        repo.make_dirs(first_dir)
        for j in range(100):
            second_dir = os.path.join(first_dir, "dir_" + str(j))
            repo.make_dirs(second_dir)
            for k in range(100):
                file_path = os.path.join(second_dir, "file_" + str(k))
                _write_random(repo, file_path)

        repo.stage(scan=True)
        repo.commit("Import 10k", local=True)

    for ipass in range(10):
        logger.info("Delete and add 100k nodes pass " + str(ipass + 1) + "/100")

        # Delete 90k files
        for i in range(90000):
            i = random.randint(0, 9)
            j = random.randint(0, 99)
            k = random.randint(0, 99)
            path = "dir_" + str(i)
            path = os.path.join(path, "dir_" + str(j))
            file_path = os.path.join(path, "file_" + str(k))
            # noinspection PyBroadException
            try:
                repo.remove_file(file_path)
            except:
                pass

        # Add/modify 10k files
        for i in range(10000):
            i = random.randint(0, 9)
            j = random.randint(0, 99)
            k = random.randint(0, 99)
            path = "dir_" + str(i)
            path = os.path.join(path, "dir_" + str(j))
            file_path = os.path.join(path, "file_" + str(k))
            _write_random(repo, file_path)

        repo.stage(scan=True)
        repo.commit("Delete files", local=True)

        # Delete 10k files
        for i in range(10000):
            i = random.randint(0, 9)
            j = random.randint(0, 99)
            k = random.randint(0, 99)
            path = "dir_" + str(i)
            path = os.path.join(path, "dir_" + str(j))
            file_path = os.path.join(path, "file_" + str(k))
            # noinspection PyBroadException
            try:
                repo.remove_file(file_path)
            except:
                pass

        # Add/modify 95k files
        for i in range(95000):
            i = random.randint(0, 9)
            j = random.randint(0, 99)
            k = random.randint(0, 99)
            path = "dir_" + str(i)
            path = os.path.join(path, "dir_" + str(j))
            file_path = os.path.join(path, "file_" + str(k))
            _write_random(repo, file_path)

        repo.stage(scan=True)
        repo.commit("Add files", local=True)

        repo.push()

    clone = repo.clone()

    for i in range(10):
        first_dir = "dir_" + str(i)
        for j in range(100):
            second_dir = os.path.join(first_dir, "dir_" + str(j))
            for k in range(100):
                file_path = os.path.join(second_dir, "file_" + str(k))
                if repo.file_exists(file_path):
                    assert repo.compare_file(clone, file_path)
                else:
                    assert not clone.file_exists(file_path), (
                        "Destination file should not exist: " + file_path
                    )
