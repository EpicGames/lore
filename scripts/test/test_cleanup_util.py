# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""What the harness's release of SWFS instances does where the service fails it.
A stand-in answers for the service, so these tests mount no instance."""

import json
import subprocess
import sys

import cleanup_util
import pytest
from cleanup_util import release_swfs_instances

pytestmark = [
    pytest.mark.smoke,
    pytest.mark.skipif(
        sys.platform != "win32",
        reason="the harness releases SWFS instances only on Windows",
    ),
]


class _Service:
    """Stands in for the `subprocess` module in `cleanup_util`. Answers `lore service
    status` with `status`, or with a status of the mounts in `mounted` where `status` is
    None, and records in `deletes` the mount of each `lore repository instance delete`. A
    delete of a mount in `failing` exits with 1 and one of a mount in `stalling` times
    out. Any other delete removes its mount from `mounted`."""

    TimeoutExpired = subprocess.TimeoutExpired

    def __init__(self, mounted: list[str], status: str | None = None):
        self.mounted = mounted
        self.status = status
        self.failing: set[str] = set()
        self.stalling: set[str] = set()
        self.deletes: list[str] = []

    def run(self, command: list[str], **_) -> subprocess.CompletedProcess:
        if command[1:] == ["--json", "service", "status"]:
            status = self.status
            if status is None:
                status = json.dumps(
                    {"tagName": "serviceStatus", "data": {"mountedPaths": self.mounted}}
                )
            return subprocess.CompletedProcess(command, 0, status, "")
        mount = command[command.index("--repository") + 1]
        self.deletes.append(mount)
        if mount in self.stalling:
            raise subprocess.TimeoutExpired(command, 120)
        if mount in self.failing:
            return subprocess.CompletedProcess(command, 1, "", "the delete failed")
        self.mounted.remove(mount)
        return subprocess.CompletedProcess(command, 0, "", "")


# The environment of a test whose commands a service carries out.
_SERVICE_ENV = {"LORE_USE_SERVICE": "1"}


def test_the_harness_does_not_ask_again_for_an_swfs_instance_whose_delete_failed(
    tmp_path, monkeypatch
):
    """An instance whose delete fails stays mounted. A later release deletes the instances
    mounted since and does not ask for that one again."""
    stuck, released, later = (
        str(tmp_path / name) for name in ("stuck", "released", "later")
    )
    service = _Service([stuck, released])
    service.failing.add(stuck)
    monkeypatch.setattr(cleanup_util, "subprocess", service)

    release_swfs_instances("lore", _SERVICE_ENV, [tmp_path])

    assert service.deletes == [stuck, released]
    assert service.mounted == [stuck]

    service.mounted.append(later)
    release_swfs_instances("lore", _SERVICE_ENV, [tmp_path])

    assert service.deletes == [stuck, released, later]
    assert service.mounted == [stuck]


def test_the_harness_leaves_the_remaining_swfs_instances_mounted_once_a_delete_times_out(
    tmp_path, monkeypatch
):
    """A delete that times out ends the release, so the instances after it are not asked
    for. A later release asks for neither that instance nor those after it."""
    first, stalled, last = (
        str(tmp_path / name) for name in ("first", "stalled", "last")
    )
    service = _Service([first, stalled, last])
    service.stalling.add(stalled)
    monkeypatch.setattr(cleanup_util, "subprocess", service)

    release_swfs_instances("lore", _SERVICE_ENV, [tmp_path])

    assert service.deletes == [first, stalled]
    assert service.mounted == [stalled, last]

    release_swfs_instances("lore", _SERVICE_ENV, [tmp_path])

    assert service.deletes == [first, stalled]


@pytest.mark.parametrize(
    "status",
    [
        "[]",
        '{"tagName": "serviceStatus", "data": null}',
        '{"tagName": "serviceStatus", "data": {"mountedPaths": null}}',
    ],
    ids=["a-list", "no-data", "no-mounted-paths"],
)
def test_the_harness_releases_nothing_where_it_cannot_read_the_service_status(
    tmp_path, monkeypatch, status
):
    """Output of `lore service status` that is JSON, but not a status the release can read,
    raises nothing from the release, which deletes no instance."""
    service = _Service([], status)
    monkeypatch.setattr(cleanup_util, "subprocess", service)

    release_swfs_instances("lore", _SERVICE_ENV, [tmp_path])

    assert service.deletes == []
