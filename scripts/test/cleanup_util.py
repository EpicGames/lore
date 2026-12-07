# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Removal of the directories the smoke tests leave on disk.

Every test writes a repository and a global config directory under pytest's
basetemp, and many write a shared store, a clone target or a whole server root
beside them. Nothing removed any of it, so a full run left about ten gigabytes
behind and each worker's peak usage was the entire session's output rather than
the handful of tests actually in flight.

Removal is best effort and never raises. A test that has already made its
assertions must not be turned red by a file the OS is slow to unlock, so the
callers here log and carry on; the end-of-session sweep in `lore_server.py`
takes whatever a per-test cleanup could not.
"""

import logging
import os
import re
import shutil
import stat
import subprocess
import sys
from pathlib import Path
from time import sleep

from lore_parsers import parse_jsonl

logger = logging.getLogger(__name__)

# Windows releases file handles asynchronously: a server we just killed, or a
# virus scanner walking in behind it, can still hold a fragment open for a short
# while after the process is gone, and the unlink fails with PermissionError
# until it lets go. Retry across roughly two seconds before giving up. POSIX
# unlinks an open file without complaint, so these delays cost nothing there.
_RETRY_DELAYS_SECONDS = (0.1, 0.25, 0.5, 1.0)


def _retry_without_readonly(func, path, exc):
    """`shutil.rmtree` error handler that clears the read-only bit and retries.

    Windows refuses `os.unlink` on a read-only file, where POSIX only asks for
    write permission on the parent directory. Lore leaves read-only files in a
    store, so on Windows the first pass over one of those raises rather than
    removes. An entry that has already gone is not an error; anything else that
    is not a permission problem is re-raised for the retry loop in
    `remove_tree` to see.
    """
    if isinstance(exc, FileNotFoundError):
        # Something removed this entry first: a duplicate in the caller's list
        # of paths, or a subprocess still tidying up as we walk. Carry on with
        # the rest of the tree rather than abandoning the walk over one entry
        # that has already reached the state we wanted.
        return
    if not isinstance(exc, PermissionError):
        raise exc
    # Add the write bit rather than assign it. stat.S_IWRITE is 0o200, so
    # assigning would strip read and execute, and a directory left at 0o200
    # cannot be listed or removed at all -- not by the retry below, and not by
    # any later attempt or by a plain rm -rf.
    mode = os.stat(path).st_mode
    if stat.S_ISDIR(mode):
        mode |= stat.S_IXUSR
    os.chmod(path, mode | stat.S_IWUSR)
    func(path)


def _lore_mount_table() -> list[tuple[str, str]]:
    """The Lore FUSE mounts in the mount table, as (mount point, source) pairs. The
    source names the instance, `lore:<instance id>`. None where there is no mount
    table to read."""
    try:
        with open("/proc/self/mountinfo") as mountinfo:
            lines = mountinfo.readlines()
    except OSError:
        return []
    mounts = []
    for line in lines:
        fields, _, rest = line.partition(" - ")
        parts = fields.split()
        filesystem = rest.split()
        if len(parts) <= 4 or len(filesystem) < 2 or filesystem[0] != "fuse.lore":
            continue
        # The table escapes a space, tab, newline or backslash as an octal triple.
        target = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m.group(1), 8)), parts[4])
        mounts.append((target, filesystem[1]))
    return mounts


def lore_mount_instance(path) -> str | None:
    """The instance id, in hex, of the Lore FUSE mount at `path`, or None where
    nothing is mounted there."""
    target = os.path.realpath(path)
    for mount, source in _lore_mount_table():
        if mount == target and source.startswith("lore:"):
            return source.removeprefix("lore:")
    return None


def _at_or_below(path: str, root: str) -> bool:
    """Whether `path` is `root` or lies below it. Compares the two as text, so both must be
    in one spelling."""
    return path == root or path.startswith(root + os.sep)


def _lore_mounts_below(path: Path) -> list[str]:
    """The Lore FUSE mounts at or below `path`, deepest first."""
    root = os.path.realpath(path)
    mounts = [target for target, _ in _lore_mount_table() if _at_or_below(target, root)]
    return sorted(mounts, key=len, reverse=True)


def detach_lore_mounts(path) -> None:
    """Detach, lazily, every Lore FUSE mount at or below `path`. A virtual clone
    stays mounted by the service past the test that made it, and a mount point
    cannot be removed while mounted; `LORE_TEST_VFS` makes every repository one."""
    fusermount = shutil.which("fusermount3")
    if fusermount is None:
        return
    for target in _lore_mounts_below(Path(path)):
        result = subprocess.run(
            [fusermount, "-u", "-z", target],
            check=False,
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            logger.warning(
                "Could not detach the Lore mount at %s: %s",
                target,
                result.stderr.strip(),
            )


def path_key(path) -> str:
    """`path` as text two spellings of one Windows path share. Not canonicalized, which fails
    on a path inside an SWFS mount."""
    return os.path.normcase(os.path.normpath(str(path))).removeprefix("\\\\?\\")


def mounted_paths(status_output: str) -> list[str]:
    """The paths of the instances a service mounts, from the output of `lore --json service
    status`. Empty where the output holds no status. Raises `AttributeError` or `TypeError`
    where a line of the output is JSON, but not of the shape of a status."""
    statuses = parse_jsonl(status_output, "serviceStatus")
    return list(statuses[-1].get("mountedPaths", [])) if statuses else []


def _swfs_mounts_below(
    lore_executable_path: str, env: dict[str, str], paths
) -> list[str]:
    """The virtual instances at or below any of `paths` that the service named by `env`
    mounts. An SWFS mount has no mount table entry, so the list is the one `lore service
    status` reports. Empty where no service answers, or where its answer can't be read."""
    try:
        status = subprocess.run(
            [lore_executable_path, "--json", "service", "status"],
            check=False,
            capture_output=True,
            # Lore writes UTF-8, whatever the code page.
            encoding="utf-8",
            errors="replace",
            env=env,
            timeout=60,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        logger.warning("Could not ask the Lore service for its mounts: %s", error)
        return []
    # A status hands over what the service logged since the last one, so it is kept, in the
    # log of the test whose cleanup read it.
    logger.info("Lore service status at cleanup:\n%s", status.stdout + status.stderr)
    try:
        mounted = mounted_paths(status.stdout)
    except (AttributeError, TypeError) as error:
        logger.warning("Could not read the mounts the Lore service reported: %r", error)
        return []
    roots = [path_key(path) for path in paths]
    below = []
    for mount in mounted:
        key = path_key(mount)
        if any(_at_or_below(key, root) for root in roots):
            below.append(mount)
    return below


def _delete_swfs_instance(
    lore_executable_path: str, env: dict[str, str], mount: str
) -> str | None:
    """Delete the instance mounted at `mount`, in the service named by `env`. Returns why the
    delete failed, or `None` where it succeeded. Raises `subprocess.TimeoutExpired` where it
    does not end within two minutes. Runs in the directory that holds `mount`, since a working
    directory inside the mount would hold it busy."""
    try:
        result = subprocess.run(
            [
                lore_executable_path,
                "--repository",
                mount,
                "--offline",
                "repository",
                "instance",
                "delete",
            ],
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            cwd=os.path.dirname(mount),
            timeout=120,
        )
    except OSError as error:
        return str(error)
    return (result.stdout + result.stderr).strip() if result.returncode else None


# The SWFS mounts no later release tries: those whose delete failed or timed out, and those
# listed after one whose delete timed out, which were never tried.
_unreleased_swfs_mounts: set[str] = set()


def release_swfs_instances(
    lore_executable_path: str, env: dict[str, str], paths
) -> None:
    """Delete the instance of every SWFS mount at or below any of `paths` that the service
    named by `env` mounts, which unmounts it. The SWFS counterpart of `detach_lore_mounts`: a
    virtual instance stays mounted by the service past the test that made it, a mount point
    cannot be removed while mounted, and a service mounts only so many instances. Only the
    service can unmount an SWFS instance, and it does so when the instance is deleted, so `env`
    is the environment of the test whose instances these are: the delete finds them in its
    global directory.

    Does nothing on a system without SWFS, or where `env` relays no command to a service: a
    test that runs a service of its own stops it, which closes its mounts. Best effort, as
    every removal here is: an instance that cannot be deleted is logged and stays mounted. A
    delete that times out ends the release and leaves the remaining instances mounted: a
    service that stalls one delete stalls the next, and the cleanup of a test counts against
    its time limit."""
    if sys.platform != "win32" or env.get("LORE_USE_SERVICE") != "1":
        return
    mounts = _swfs_mounts_below(lore_executable_path, env, paths)
    for index, mount in enumerate(mounts):
        if mount in _unreleased_swfs_mounts:
            continue
        try:
            failure = _delete_swfs_instance(lore_executable_path, env, mount)
        except subprocess.TimeoutExpired as error:
            logger.warning(
                "Could not release the SWFS instance at %s: %s", mount, error
            )
            _unreleased_swfs_mounts.update(mounts[index:])
            return
        if failure is not None:
            logger.warning(
                "Could not release the SWFS instance at %s: %s", mount, failure
            )
            _unreleased_swfs_mounts.add(mount)


def remove_tree(path, *, label: str = "test data") -> bool:
    """Remove `path` and everything under it, returning whether it is gone. A
    Lore mount below it is detached first.

    Never raises: a cleanup failure is reported as a warning and a `False`
    return, because losing a directory to a stuck handle is a disk-space
    problem and failing the test that created it would be a correctness one.
    """
    path = Path(path)
    detach_lore_mounts(path)
    attempts = len(_RETRY_DELAYS_SECONDS) + 1
    for attempt in range(attempts):
        try:
            shutil.rmtree(path, onexc=_retry_without_readonly)
            return True
        except OSError as error:
            # Success is the tree being gone, not the call returning cleanly.
            # Checking rather than trusting the exception type keeps a
            # already-removed path (a duplicate entry, a test that cleaned up
            # after itself) from being reported as a failure, and stops a
            # vanished child from being read as a removed parent.
            if not path.exists():
                return True
            if attempt == attempts - 1:
                logger.warning("Could not remove %s at %s: %s", label, path, error)
                return False
            sleep(_RETRY_DELAYS_SECONDS[attempt])
    return False


def remove_tree_contents(path, *, label: str = "test data") -> bool:
    """Empty `path` without removing `path` itself, returning whether it is bare.

    The session sweep runs against pytest's basetemp, which is a directory the
    user may have named with `--basetemp` and which pytest's own numbered
    directory bookkeeping still owns. Emptying it returns the disk without
    reaching into either.
    """
    path = Path(path)
    if not path.is_dir():
        return True
    try:
        # Listed up front, and inside the guard: this runs from
        # pytest_sessionfinish, where an escaping OSError would turn a run whose
        # tests have all passed into an INTERNALERROR with a non-zero exit.
        entries = list(path.iterdir())
    except OSError as error:
        logger.warning("Could not list %s at %s: %s", label, path, error)
        return False
    emptied = True
    for entry in entries:
        # A symlink to a directory is unlinked, not walked: pytest points a
        # `<basename>current` symlink at the newest numbered directory, and
        # following it would remove the target twice.
        if entry.is_dir() and not entry.is_symlink():
            emptied &= remove_tree(entry, label=label)
            continue
        try:
            entry.unlink()
        except FileNotFoundError:
            pass
        except OSError as error:
            logger.warning("Could not remove %s at %s: %s", label, entry, error)
            emptied = False
    return emptied
