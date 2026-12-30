# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Where `conftest.py` puts the directories of a test marked `verified_volume`: the file system it
reads of a directory, and which file systems it accepts for which binaries."""

import platform
from pathlib import Path

import conftest
import pytest
from artifact_variant import STAMP_MARKER, TEST_UTIL_BUILD_MARK

pytestmark = pytest.mark.smoke

ON_ANY = pytest.mark.verified_volume.mark
ON_DISK = pytest.mark.verified_volume(on_tmpfs=False).mark


@pytest.fixture
def clients(scratch_dir):
    """Stand-ins for a client binary built with `test-util` and for one built without it."""
    directory = scratch_dir("clients", create=True)
    with_test_util, without = directory / "with-test-util", directory / "without"
    with_test_util.write_bytes(STAMP_MARKER + b"\0" + TEST_UTIL_BUILD_MARK)
    without.write_bytes(STAMP_MARKER + b"\0" * 17)
    return str(with_test_util), str(without)


@pytest.mark.parametrize("system", ["Linux", "Darwin"])
def test_a_tmpfs_is_accepted_only_for_binaries_that_carry_test_util(
    monkeypatch, clients, system
):
    monkeypatch.setattr(platform, "system", lambda: system)
    verified = conftest.VERIFIED_FILE_SYSTEMS[system]
    with_test_util, without = clients

    assert "tmpfs" not in verified
    assert conftest._accepted_file_systems(ON_ANY, with_test_util) == verified | {
        "tmpfs"
    }
    assert conftest._accepted_file_systems(ON_ANY, without) == verified
    assert conftest._accepted_file_systems(ON_DISK, with_test_util) == verified


@pytest.mark.skipif(
    platform.system() != "Linux", reason="looks for a tmpfs at /dev/shm"
)
def test_a_directory_on_a_tmpfs_is_refused_unless_a_tmpfs_is_accepted():
    shm = Path("/dev/shm")
    if not shm.is_dir() or conftest._file_system(shm) != "tmpfs":
        pytest.skip("no tmpfs at /dev/shm")
    verified = conftest.VERIFIED_FILE_SYSTEMS["Linux"]
    assert conftest._refusal(shm, verified) == "tmpfs"
    assert conftest._refusal(shm, verified | {"tmpfs"}) is None


@pytest.mark.skipif(
    platform.system() not in ("Linux", "Darwin"), reason="no file system is read"
)
def test_the_file_system_of_a_directory_is_read_by_name():
    directory, kind = {"Linux": ("/proc", "proc"), "Darwin": ("/dev", "devfs")}[
        platform.system()
    ]
    assert conftest._file_system(Path(directory)) == kind
