# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Volumes that macOS smoke tests mount from disk images of their own.

An attached image stays attached, and its mount point can't be removed, until something detaches
it or the machine restarts. `hdiutil` can fail to detach an image, and a killed run detaches none.
So a test tries again to detach its image, an image that stays attached is a warning, and each new
volume first detaches the images that killed runs left. A run holds the lock beside its image while
it uses the image, and the system releases the lock of a process that dies.
"""

import contextlib
import os
import plistlib
import re
import subprocess
import warnings
from pathlib import Path
from time import monotonic, sleep

from service_util import held_lock, lock_is_held

LOCK_NAME = "volume.lock"

_CLEANUP_SECONDS = 60
_CLEANUP_WAIT_SECONDS = 120

# The path of an image `mounted_volume` made.
_IMAGE = re.compile(r"/\w+_imageSmokeTest_[A-Z0-9]{12}/volume\.dmg$")

_TIMEOUT_SECONDS = 60
_RETRY_DELAYS_SECONDS = (0.5, 1, 2, 4)


class DiskImageError(Exception):
    """A command on a disk image failed, or didn't end in time."""


def _run(*command: str) -> bytes:
    """The output of `command`."""
    try:
        return subprocess.run(
            command, capture_output=True, check=True, timeout=_TIMEOUT_SECONDS
        ).stdout
    except subprocess.CalledProcessError as error:
        raise DiskImageError(error.stderr.decode(errors="replace").strip()) from error
    except subprocess.TimeoutExpired as error:
        raise DiskImageError(str(error)) from error


def _first(parts: list[dict[str, str]], key: str) -> str | None:
    """The value of `key` in the first of `parts` that has it."""
    return next((part[key] for part in parts if key in part), None)


def _attached_images() -> dict[Path, tuple[str | None, str | None]]:
    """The mount point and a device of each attached disk image, by the path of its file. An image
    that isn't mounted has no mount point, and one that is being attached may have no device."""
    return {
        Path(image["image-path"]): (
            _first(image.get("system-entities", []), "mount-point"),
            _first(image.get("system-entities", []), "dev-entry"),
        )
        for image in plistlib.loads(_run("hdiutil", "info", "-plist"))["images"]
        if "image-path" in image
    }


def _detach(image: Path, delays: tuple[float, ...]) -> None:
    """Detaches `image` if it's attached, with a try after each of `delays`. A failed try is the last
    if it ends `_CLEANUP_SECONDS` or more after the start. Warns where the image stays attached,
    since a failed cleanup doesn't fail a test.

    Unmounts the volume first: `hdiutil` fails where a directory above the mount point was
    renamed, as pytest renames the directory of an old run."""
    deadline = monotonic() + _CLEANUP_SECONDS
    for delay in delays:
        sleep(delay)
        try:
            attached = _attached_images().get(image)
            if attached is None:
                return
            mount, device = attached
            if device is None:
                raise DiskImageError("hdiutil lists no device for it")
            if mount is not None:
                with contextlib.suppress(DiskImageError):
                    _run("/sbin/umount", "-f", mount)
            _run("hdiutil", "detach", "-force", device)
            return
        except DiskImageError as error:
            failure = error
        if monotonic() >= deadline:
            break
    warnings.warn(f"The disk image {image} stays attached: {failure}", stacklevel=2)


def _cleanup_lock() -> Path:
    """The lock file of the process that detaches abandoned images: one for each user, in /tmp
    whatever the process's temporary directory is, since `hdiutil` lists the images of all runs."""
    return Path("/tmp") / f"lore-smoke-volumes-{os.getuid()}.lock"


def _detach_abandoned() -> None:
    """Tries once to detach each image of a smoke test whose run holds no lock on it, and whose
    files may be gone already. Starts on no further image after `_CLEANUP_SECONDS`. One process
    does this at a time: a device that another frees could name a new image by the time this
    detaches it."""
    try:
        with held_lock(_cleanup_lock(), _CLEANUP_WAIT_SECONDS):
            deadline = monotonic() + _CLEANUP_SECONDS
            for image in _attached_images():
                if _IMAGE.search(str(image)) and not lock_is_held(
                    image.with_name(LOCK_NAME)
                ):
                    if monotonic() >= deadline:
                        raise TimeoutError(f"no time left for {image}")
                    _detach(image, delays=(0,))
    except (DiskImageError, OSError) as error:
        warnings.warn(f"Abandoned disk images may stay attached: {error}", stacklevel=2)


@contextlib.contextmanager
def mounted_volume(directory: Path, mount: Path, file_system: str, size: str):
    """Mounts a new volume of `file_system` at `mount`, from an image it makes in `directory`.
    `scratch_dir` made that directory for a name that ends in `_image`, by which `_IMAGE` finds the
    image once its run was killed. Raises `DiskImageError` where hdiutil can't make a volume."""
    image = Path(os.path.realpath(directory)) / "volume.dmg"
    with held_lock(image.with_name(LOCK_NAME)):
        _detach_abandoned()
        try:
            _run(
                "hdiutil",
                "create",
                "-size",
                size,
                "-fs",
                file_system,
                "-volname",
                "LoreTest",
                str(image),
            )
            _run(
                "hdiutil",
                "attach",
                "-nobrowse",
                "-mountpoint",
                str(mount),
                str(image),
            )
            yield
        finally:
            _detach(image, delays=(0, *_RETRY_DELAYS_SECONDS))
