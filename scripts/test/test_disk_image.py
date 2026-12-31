# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""How the volumes of macOS smoke tests are detached: where `hdiutil` fails, and where the run that
mounted one was killed. A stand-in answers for `hdiutil`, except in the test that kills a run."""

import itertools
import math
import os
import plistlib
import shutil
import subprocess
import sys
import warnings
from pathlib import Path

import disk_image
import pytest
from disk_image import LOCK_NAME, DiskImageError, mounted_volume
from service_util import held_lock

pytestmark = [
    pytest.mark.smoke,
    pytest.mark.skipif(
        sys.platform == "win32", reason="an image is found by its Unix path"
    ),
]


class _Hdiutil:
    """Stands in for the `subprocess` module in `disk_image`. Keeps the device of each attached
    image, and its mount point while it's mounted, in `attached`, and the device of each detach in
    `detaches`. As on macOS, a detach fails where the image is mounted below a directory in
    `renamed`. The next `failing_detaches` detaches fail and leave the image attached. With
    `fails_after`, each command of that name fails: `umount` at once, any other after its work.
    Calls `after_detach`, if set, once after a detach that works. The next `lists_without_devices`
    lists name no device."""

    CalledProcessError = subprocess.CalledProcessError
    TimeoutExpired = subprocess.TimeoutExpired

    def __init__(self):
        self.attached: dict[str, dict[str, str]] = {}
        self.renamed: set[str] = set()
        self.detaches: list[str] = []
        self.failing_detaches = 0
        self.fails_after = None
        self.after_detach = None
        self.lists_without_devices = 0
        self._devices = itertools.count(4)

    def attach(self, image: Path, mount: str | None = None) -> str:
        device = f"/dev/disk{next(self._devices)}"
        self.attached[str(image)] = {"dev-entry": device}
        if mount is not None:
            self.attached[str(image)]["mount-point"] = mount
        return device

    def _image(self, key: str, value: str) -> str:
        (image,) = (i for i, part in self.attached.items() if part.get(key) == value)
        return image

    def run(self, command: tuple[str, ...], **_) -> subprocess.CompletedProcess:
        if command[0] == "/sbin/umount":
            if self.fails_after == "umount":
                raise subprocess.CalledProcessError(1, command, b"", b"not found")
            del self.attached[self._image("mount-point", command[-1])]["mount-point"]
            return subprocess.CompletedProcess(command, 0, b"", b"")
        output, failed = b"", command[1] == self.fails_after
        if command[1] == "info":
            images = [
                {"image-path": image, "system-entities": [part]}
                for image, part in self.attached.items()
            ]
            if self.lists_without_devices > 0:
                self.lists_without_devices -= 1
                images = [image | {"system-entities": [{}]} for image in images]
            output = plistlib.dumps({"images": images})
        elif command[1] == "attach":
            self.attach(Path(command[-1]), command[command.index("-mountpoint") + 1])
        elif command[1] == "create" and failed:
            self.attach(Path(command[-1]))
        elif command[1] == "detach":
            self.detaches.append(command[-1])
            image = self._image("dev-entry", command[-1])
            mount = self.attached[image].get("mount-point")
            stays = self.failing_detaches > 0 or (
                mount is not None and os.path.dirname(mount) in self.renamed
            )
            failed = failed or stays
            self.failing_detaches -= 1
            if not stays:
                del self.attached[image]
                if self.after_detach is not None:
                    after, self.after_detach = self.after_detach, None
                    after()
        if failed:
            raise subprocess.CalledProcessError(1, command, b"", b"Resource busy")
        return subprocess.CompletedProcess(command, 0, output, b"")


@pytest.fixture
def hdiutil(monkeypatch, scratch_dir) -> _Hdiutil:
    """The stand-in, with a cleanup lock of its own, so that no other run holds it."""
    stand_in = _Hdiutil()
    lock = scratch_dir("cleanup", create=True) / "cleanup.lock"
    monkeypatch.setattr(disk_image, "_cleanup_lock", lambda: lock)
    monkeypatch.setattr(disk_image, "_CLEANUP_WAIT_SECONDS", 0)
    monkeypatch.setattr(disk_image, "subprocess", stand_in)
    monkeypatch.setattr(disk_image, "sleep", lambda _: None)
    return stand_in


@pytest.fixture
def volume(scratch_dir):
    """Returns a function that mounts a volume in directories of its own."""

    def _volume(file_system: str = "HFS+", size: str = "50m"):
        directory = scratch_dir("volume_image", create=True)
        return mounted_volume(
            directory, scratch_dir("volume", create=True), file_system, size
        )

    return _volume


def test_a_volume_is_detached_where_the_first_detaches_fail(hdiutil, volume):
    hdiutil.failing_detaches = 2

    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with volume():
            assert len(hdiutil.attached) == 1

    assert not hdiutil.attached


def test_a_volume_that_stays_attached_is_a_warning(hdiutil, volume):
    hdiutil.failing_detaches = math.inf

    with pytest.warns(UserWarning), volume():
        pass

    assert len(hdiutil.attached) == 1


def test_a_volume_is_not_tried_again_after_the_time_for_it(
    hdiutil, volume, monkeypatch
):
    hdiutil.failing_detaches = math.inf
    clock = itertools.count(step=disk_image._CLEANUP_SECONDS)
    monkeypatch.setattr(disk_image, "monotonic", lambda: next(clock))

    with pytest.warns(UserWarning), volume():
        pass

    assert len(hdiutil.detaches) == 1


@pytest.mark.parametrize("command", ["create", "attach"])
def test_an_image_is_detached_where_the_command_that_attached_it_fails(
    hdiutil, volume, command
):
    hdiutil.fails_after = command

    with pytest.raises(DiskImageError), volume():
        pass

    assert not hdiutil.attached


def test_a_volume_in_use_stays_attached_where_another_is_mounted(hdiutil, volume):
    with volume(), volume():
        assert len(hdiutil.attached) == 2


def test_a_command_that_does_not_end_in_time_fails(hdiutil, volume, monkeypatch):
    def run(command, timeout, **_):
        raise subprocess.TimeoutExpired(command, timeout)

    monkeypatch.setattr(hdiutil, "run", run)

    with pytest.warns(UserWarning), pytest.raises(DiskImageError), volume():
        pass


def test_a_new_volume_detaches_only_the_images_of_runs_that_ended(
    hdiutil, volume, scratch_dir
):
    removed = scratch_dir("removed_image") / "volume.dmg"
    released = scratch_dir("released_image", create=True) / "volume.dmg"
    released.with_name(LOCK_NAME).touch()
    of_no_fixture = [
        scratch_dir("downloads") / "volume.dmg",
        scratch_dir("downloads_image", unique=False) / "volume.dmg",
        scratch_dir("downloads_image") / "backup.dmg",
    ]
    hdiutil.renamed.add("/garbage")
    abandoned = [
        hdiutil.attach(removed, "/garbage/volume"),
        hdiutil.attach(released, "/old/volume"),
    ]
    for image in of_no_fixture:
        hdiutil.attach(image, f"/Volumes/{image.parent.name}")

    with volume():
        assert len(hdiutil.attached) == 4
        assert hdiutil.detaches == abandoned

    assert set(hdiutil.attached) == {str(image) for image in of_no_fixture}


def test_an_abandoned_image_that_stays_attached_keeps_none_other_attached(
    hdiutil, volume, scratch_dir, recwarn
):
    stuck, other = (scratch_dir(name) / "volume.dmg" for name in ("a_image", "b_image"))
    hdiutil.attach(stuck)
    hdiutil.attach(other)
    hdiutil.failing_detaches = 1

    with volume():
        assert str(stuck) in hdiutil.attached
        assert str(other) not in hdiutil.attached
        assert len(recwarn) == 1


@pytest.mark.parametrize("problem", ["the list fails", "no time", "no access"])
def test_a_volume_is_mounted_where_abandoned_images_cannot_be_detached(
    hdiutil, volume, scratch_dir, recwarn, monkeypatch, problem
):
    hdiutil.attach(scratch_dir("abandoned_image") / "volume.dmg")
    if problem == "the list fails":
        hdiutil.fails_after = "info"
    elif problem == "no time":
        monkeypatch.setattr(disk_image, "_CLEANUP_SECONDS", 0)
    else:
        monkeypatch.setattr(disk_image, "_cleanup_lock", lambda: Path("/"))

    with volume():
        assert len(hdiutil.attached) == 2
        assert not hdiutil.detaches
        assert len(recwarn) == 1


def test_a_device_that_another_image_got_is_not_detached(hdiutil, volume, scratch_dir):
    first, second = (
        scratch_dir(name) / "volume.dmg" for name in ("a_image", "b_image")
    )
    hdiutil.attach(first)
    hdiutil.attach(second)

    def reuse_the_device():
        hdiutil.attached["/other.dmg"] = hdiutil.attached.pop(str(second))

    hdiutil.after_detach = reuse_the_device

    with volume():
        assert "/other.dmg" in hdiutil.attached


def test_an_image_without_a_device_yet_is_no_failure(hdiutil, volume):
    hdiutil.attached["/being attached.dmg"] = {}

    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with volume():
            assert len(hdiutil.attached) == 2

    assert list(hdiutil.attached) == ["/being attached.dmg"]


def test_a_volume_is_detached_where_its_device_is_listed_late(hdiutil, volume):
    with volume():
        hdiutil.lists_without_devices = 1

    assert not hdiutil.attached


def test_a_volume_is_detached_where_its_unmount_fails(hdiutil, volume):
    hdiutil.fails_after = "umount"

    with volume():
        assert len(hdiutil.attached) == 1

    assert not hdiutil.attached


def test_abandoned_images_are_left_to_the_process_that_detaches_them(
    hdiutil, volume, scratch_dir, recwarn
):
    hdiutil.attach(scratch_dir("abandoned_image") / "volume.dmg")

    with held_lock(disk_image._cleanup_lock()), volume():
        assert len(hdiutil.attached) == 2
        assert not hdiutil.detaches
        assert len(recwarn) == 1


# Mounts a volume, says so, and keeps it mounted until it's killed.
_MOUNT_AND_WAIT = """
import sys
from pathlib import Path
from disk_image import mounted_volume

directory, mount, file_system, size = sys.argv[1:]
with mounted_volume(Path(directory), Path(mount), file_system, size):
    print("mounted", flush=True)
    sys.stdin.read()
"""


@pytest.mark.verified_volume(on_tmpfs=False)
@pytest.mark.skipif(sys.platform != "darwin", reason="only macOS has hdiutil")
@pytest.mark.parametrize("file_system, size", [("HFS+", "50m"), ("APFS", "100m")])
def test_a_new_volume_detaches_that_of_a_killed_run(scratch_dir, file_system, size):
    """A volume stays mounted while the run that mounted it uses it, and after that run is killed,
    until the next volume is mounted. The directory of the killed run is renamed and its image is
    removed before that, as pytest does with an old run. pytest does so only in the machine's
    temporary directory. On a tmpfs, macOS lists the mount at its old path after a rename."""
    images = [scratch_dir("volume_image", create=True) for _ in range(3)]
    mounts = [scratch_dir("volume", create=True) for _ in range(3)]
    try:
        with mounted_volume(images[2], mounts[2], file_system, size):
            pass
    except DiskImageError as error:
        pytest.skip(f"hdiutil cannot make a volume here: {error}")

    killed = scratch_dir("killed", create=True)
    killed_image = killed / killed.name.replace("killed", "killed_image")
    killed_image.mkdir()
    mount = killed / "volume"
    mount.mkdir()
    with subprocess.Popen(
        [
            sys.executable,
            "-c",
            _MOUNT_AND_WAIT,
            killed_image,
            mount,
            file_system,
            size,
        ],
        cwd=os.path.dirname(disk_image.__file__),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as run:
        answer = run.stdout.readline().strip()
        assert answer == "mounted"
        with mounted_volume(images[0], mounts[0], file_system, size):
            assert mount.is_mount(), "in use"
        # No other run detaches abandoned images while this one holds the lock.
        with held_lock(disk_image._cleanup_lock(), wait_seconds=120):
            run.kill()
            run.wait()
            garbage = killed.rename(scratch_dir("garbage"))
            mount = garbage / mount.name
            assert mount.is_mount(), "abandoned"
            shutil.rmtree(garbage / killed_image.name)

    with mounted_volume(images[1], mounts[1], file_system, size):
        assert not mount.is_mount()

    attached_in = {image.parent for image in disk_image._attached_images()}
    assert not attached_in & {killed_image, garbage / killed_image.name, *images}
