# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import atexit
import collections
import ctypes
import functools
import json
import logging
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path
from time import monotonic, sleep

import pytest
from artifact_variant import EXPECTS_TEST_UTIL, lacks_test_util_mark
from cleanup_util import release_swfs_instances, remove_tree
from lore_server import (
    _get_shared_tmp_dir,
    _get_worker_id,
    _SessionCleanup,
    allocate_free_port,
    ends_with_launcher,
    ends_with_session,
    generate_server_config,
    launch_lore_server,
    lore_local_server,
)
from service_util import (
    LORE_SERVICE_LISTENING_MESSAGE,
    LORE_SERVICE_SOCKET_VAR,
    LORE_TEST_EXTERNAL_ROOT_ON_TMPFS_VAR,
    LORE_TEST_SERVICE_SOCKET_VAR,
    LORE_TEST_SHARED_SERVICE_VAR,
    LORE_TEST_VFS_VAR,
    remove_service_claim,
    service_claim_is_held,
    service_supported,
    stop_lore_service,
)

from lore import Lore, lore_test_env

logger = logging.getLogger(__name__)

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]

# The tests fork a child for every lore they run, while gRPC may serve or call
# in this process. With fork support on, gRPC restarts its poller in each child,
# and on macOS the poller logs to the child's stderr before it execs, which the
# tests read as the command's output. No test uses gRPC in a forked child. gRPC
# reads the setting when it first initializes, after this module is imported.
os.environ["GRPC_ENABLE_FORK_SUPPORT"] = "false"


def pytest_addoption(parser):
    """
    get lore server and client executable locations from command line
    """

    parser.addoption(
        "--lore-client-binary",
        action="store",
        default="debug",
        help="Which lore client binary to use: debug or release (the binary in that directory "
        "of the target directory cargo reports, target/ by default, where cargo build, "
        "cargo build --release and scripts/build-both.py write it), or a path.",
    )
    parser.addoption(
        "--lore-server-binary",
        action="store",
        default="debug",
        help="Which lore server binary to use: debug or release (the binary in that directory "
        "of the target directory cargo reports, target/ by default, where cargo build, "
        "cargo build --release and scripts/build-both.py write it), or a path.",
    )
    parser.addoption(
        "--test-base-directory",
        action="store",
        default=None,
        help="The directory where test agnostic/setup files are created",
    )
    parser.addoption(
        "--lore-server-hostname",
        action="store",
        default="127.0.0.1",
        help="The host name Lore Server has",
    )
    parser.addoption(
        "--lore-remote-url",
        action="store",
        default=None,
        help="Which remote url to point Lore at. If unset, composed from resolved ports.",
    )
    parser.addoption(
        "--use-grpc",
        action="store_true",
        default=False,
        help="Use gRPC protocol instead of QUIC for storage operations.",
    )
    parser.addoption(
        "--lore-remote-http-port",
        action="store",
        default=None,
        help="Which remote http port to point Lore at. If unset, an OS-allocated free port is used.",
    )
    parser.addoption(
        "--lore-remote-quic-port",
        action="store",
        default=None,
        help="Which remote UDP port to point Lore at. If unset, an OS-allocated free port is used.",
    )
    parser.addoption(
        "--lore-remote-grpc-port",
        action="store",
        default=None,
        help="Which remote TCP port to point Lore at. If unset, an OS-allocated free port is used.",
    )
    parser.addoption(
        "--lore-remote-internal-port",
        action="store",
        default=None,
        help="Which remote ports to point Lore Server internal gRPC (TCP) and QUIC (UDP) endpoints at. If unset, an OS-allocated free port is used.",
    )
    parser.addoption(
        "--disable-local-server",
        action="store_true",
        default=False,
        help="Whether or not to ever run an instance of loreserver",
    )
    parser.addoption(
        "--disable-auto-server",
        action="store_true",
        default=False,
        help="Whether or not to automatically run a session instance of loreserver",
    )
    parser.addoption(
        "--lore-server-log-level",
        action="store",
        default="info",
        help="RUST_LOG level for the Lore server (e.g. debug, info, warn)",
    )
    parser.addoption(
        "--keep-test-data",
        action="store_true",
        default=False,
        help=(
            "Leave repositories, stores and server roots on disk after the run. "
            "Off by default: the suite writes about ten gigabytes per session, "
            "so it is removed as it goes. Turn this on to inspect the state a "
            "failing test left behind, including the server log."
        ),
    )


@pytest.fixture(scope="session")
def keep_test_data(request):
    """Whether the run leaves its repositories and stores on disk."""
    return request.config.getoption("--keep-test-data")


@pytest.fixture(scope="function")
def new_lore_repo(
    lore_executable_path,
    lore_remote_url,
    tmp_path_factory,
    global_dir_name,
    lore_subprocess_env,
    keep_test_data,
    scratch_dir,
    request,
):
    """
    Returns a function that can be used to create a new lore repo.

    Every repository handed out is removed when the test ends, whether it passed
    or failed. Takes `scratch_dir` so that this cleanup runs before that one: a
    test may leave an instance at a scratch path, which is released here first.
    """
    created_paths: list[str] = []

    def _new_lore_repo(
        name=None,
        remote_path=None,
        repo_id=None,
        create_repo=True,
        remote_url=None,
        environment_vars: dict[str, str] | None = None,
    ):
        if name is None:
            name = ""
        name = Lore.generate_random_name(name)
        path = str(tmp_path_factory.getbasetemp() / name)
        # Recorded before the client is asked to create anything, so a
        # repository that fails halfway through creation is still cleaned up.
        created_paths.append(path)
        return Lore(
            lore_executable_path=lore_executable_path,
            path=path,
            name=name,
            base_env=lore_subprocess_env,
            environment_vars=environment_vars,
            remote_path=remote_path,
            remote_url=remote_url,
            repo_id=repo_id,
            create_repo=create_repo,
            # Shared with the repository so anything it clones -- which lands
            # beside it, not inside it -- is removed with the test as well.
            created_paths=created_paths,
        )

    yield _new_lore_repo

    if keep_test_data:
        return
    # Wherever the test left them: a moved instance is in none of `created_paths`. Only this
    # process makes instances below its base temp directory, one test at a time, so no
    # instance mounted there belongs to a test still running. One that an earlier release
    # failed to delete, or gave up before trying, is not tried again. A scratch path can lie
    # outside the base temp directory, in a directory other workers share, so there only the
    # instances at or below the test's own scratch paths are released.
    release_swfs_instances(
        lore_executable_path,
        lore_subprocess_env,
        [tmp_path_factory.getbasetemp(), *request.node.stash[SCRATCH_PATHS]],
    )
    # Newest first, so an instance created over another one's shared store goes
    # before the store it points at.
    for path in reversed(created_paths):
        remove_tree(path, label="test repository")


@pytest.fixture(autouse=True)
def _remove_tmp_path(request, keep_test_data):
    """Remove the per-test `tmp_path` when the test ends, pass or fail.

    pytest has no retention policy that does this. "failed" removes the
    directory only for tests that *passed*, and "none" governs how many previous
    sessions' basetemps survive rather than anything per test, so a test taking
    `tmp_path` would otherwise hold its directory until the end of the session.
    Autouse, so this holds for tests added later without them having to know.

    Read from `funcargs` rather than requested as a fixture: requesting it would
    create a `tmp_path` for every test in the suite, and asking for it here only
    to find out whether it exists would defeat the point.
    """
    yield
    if keep_test_data:
        return
    tmp_path = request.node.funcargs.get("tmp_path")
    if tmp_path is not None:
        remove_tree(tmp_path, label="tmp_path")


# The file systems Lore verifies on each system as local and durable, as `volume.rs` in lore-io
# lists them, by the names `_file_system` gives.
VERIFIED_FILE_SYSTEMS = {
    "Linux": frozenset(
        ("btrfs", "xfs", "bcachefs", "ext2", "ext3", "ext4", "zfs", "overlay")
    ),
    "Darwin": frozenset(("apfs",)),
}


def _linux_file_system(path: Path) -> str:
    """The type of the file system that holds the existing `path`, from the mount of the longest
    mount point above it in `/proc/self/mountinfo`."""
    resolved = os.path.realpath(path)
    best, kind = "", "unknown"
    with open("/proc/self/mountinfo") as table:
        for line in table:
            fields = line.split()
            mount_point = fields[4].replace("\\040", " ")
            below = resolved == mount_point or resolved.startswith(
                mount_point.rstrip("/") + "/"
            )
            if below and len(mount_point) >= len(best):
                best, kind = mount_point, fields[fields.index("-") + 1]
    return kind


class _MacosStatfs(ctypes.Structure):
    """macOS's `struct statfs`, in its 64-bit inode form."""

    _fields_ = [
        ("f_bsize", ctypes.c_uint32),
        ("f_iosize", ctypes.c_int32),
        ("f_blocks", ctypes.c_uint64),
        ("f_bfree", ctypes.c_uint64),
        ("f_bavail", ctypes.c_uint64),
        ("f_files", ctypes.c_uint64),
        ("f_ffree", ctypes.c_uint64),
        ("f_fsid", ctypes.c_int32 * 2),
        ("f_owner", ctypes.c_uint32),
        ("f_type", ctypes.c_uint32),
        ("f_flags", ctypes.c_uint32),
        ("f_fssubtype", ctypes.c_uint32),
        ("f_fstypename", ctypes.c_char * 16),
        ("f_mntonname", ctypes.c_char * 1024),
        ("f_mntfromname", ctypes.c_char * 1024),
        ("f_flags_ext", ctypes.c_uint32),
        ("f_reserved", ctypes.c_uint32 * 7),
    ]


def _macos_file_system(path: Path) -> str:
    """The type of the file system that holds the existing `path`, which `statfs` names, as Lore
    reads it."""
    libc = ctypes.CDLL(None, use_errno=True)
    # On x86-64 the plain name is the form with 32-bit inodes.
    statfs = libc["statfs$INODE64" if platform.machine() == "x86_64" else "statfs"]
    status = _MacosStatfs()
    if statfs(os.fsencode(path), ctypes.byref(status)) != 0:
        errno = ctypes.get_errno()
        raise OSError(errno, os.strerror(errno), str(path))
    return status.f_fstypename.decode()


def _file_system(path: Path) -> str:
    """The type of the file system that holds the existing `path`, on Linux or macOS."""
    if platform.system() == "Darwin":
        return _macos_file_system(path)
    return _linux_file_system(path)


# The paths `scratch_dir` has handed out to a test.
SCRATCH_PATHS = pytest.StashKey[list[Path]]()

# The scratch directory made beside the outermost Lore working tree that holds the rootdir.
BESIDE_TREE = "lore-test-scratch"


def _outermost_tree(path: Path):
    """The outermost directory at or above `path` that holds a `.lore` directory, if any."""
    trees = [
        ancestor for ancestor in [path, *path.parents] if (ancestor / ".lore").is_dir()
    ]
    return trees[-1] if trees else None


def _refusal(candidate: Path, accepted: frozenset | None):
    """Why `candidate` can't hold a test's global directory and move targets, made where it is
    missing: the working tree it lies in, or its file system, where that is none of the `accepted`
    ones. `None` where it can. No file system is checked where `accepted` is `None`."""
    tree = _outermost_tree(candidate)
    if tree is not None:
        return f"inside the Lore working tree at {tree}"
    candidate.mkdir(parents=True, exist_ok=True)
    if accepted is None:
        return None
    kind = _file_system(candidate)
    return None if kind in accepted else kind


@functools.cache
def _client_reads_test_points(client: str) -> bool:
    """Whether the Lore executable at `client` was built with `test-util`. It reads the file once,
    since a run's tests share one executable."""
    return not lacks_test_util_mark(client)


def _accepted_file_systems(marker, client: str) -> frozenset | None:
    """The file systems a test marked `verified_volume` by `marker` can keep the external root on
    with the Lore executable `client`: the ones Lore verifies, and a tmpfs where `client` was built
    with `test-util`, unless the mark says `on_tmpfs=False`. `None` on Windows, whose temp
    directories are on volumes Lore verifies."""
    verified = VERIFIED_FILE_SYSTEMS.get(platform.system())
    if (
        verified is None
        or not marker.kwargs.get("on_tmpfs", True)
        or not _client_reads_test_points(client)
    ):
        return verified
    return verified | {"tmpfs"}


# The scratch directories beside a working tree this process chose, removed as it ends.
_MADE_BESIDE_TREE: set = set()


def _remove_if_empty(path: Path):
    try:
        path.rmdir()
    except OSError:
        pass


def _verified_scratch_base(config, tmp_path_factory, accepted) -> Path:
    """Where a test marked `verified_volume` makes its global directory and the targets it moves
    the external root to: the first of pytest's base temp directory, `target/tmp` under the
    rootdir, and a directory beside the outermost Lore working tree that holds the rootdir, in
    that tree's parent, with no Lore working tree above it and on one of the `accepted` file
    systems (`_accepted_file_systems`). The last is made where needed and removed, once empty, as
    the process that chose it ends. Fails, naming each candidate and why it was refused, where none
    qualifies."""
    build_tmp = Path(config.rootpath) / "target" / "tmp"
    tree = _outermost_tree(build_tmp)
    candidates = [tmp_path_factory.getbasetemp(), build_tmp]
    if tree is not None:
        candidates.append(tree.parent / BESIDE_TREE)
    refused = []
    for index, candidate in enumerate(candidates):
        why = _refusal(candidate, accepted)
        if why is None:
            if index == 2 and candidate not in _MADE_BESIDE_TREE:
                _MADE_BESIDE_TREE.add(candidate)
                atexit.register(_remove_if_empty, candidate)
            return candidate
        refused.append(f"{candidate} ({why})")
    pytest.fail(
        "no scratch directory is on a file system the external root can be on, outside any Lore "
        "working tree: " + ", ".join(refused)
    )


@pytest.fixture(scope="function")
def scratch_base(request, tmp_path_factory, monkeypatch) -> Path:
    """The directory a test's scratch paths and global directory go in: a verified one for a test
    marked `verified_volume`, else pytest's base temp directory. Where the verified one is on a
    tmpfs, the commands and services of the test accept it for the external root. A fixture, so
    that it is worked out once for a test."""
    marker = request.node.get_closest_marker("verified_volume")
    if marker is None:
        return tmp_path_factory.getbasetemp()
    accepted = _accepted_file_systems(marker, _resolved_client_path(request.config))
    base = _verified_scratch_base(request.config, tmp_path_factory, accepted)
    if accepted is not None and _file_system(base) == "tmpfs":
        monkeypatch.setenv(LORE_TEST_EXTERNAL_ROOT_ON_TMPFS_VAR, "1")
    return base


@pytest.fixture(scope="function")
def scratch_dir(scratch_base, keep_test_data, request):
    """Returns a function handing out paths beside the test's repositories for
    the test to create things at -- shared stores, clone targets, instances --
    each removed when the test ends, pass or fail.

    Paths are handed out rather than created, because the Lore commands under
    test expect to create the directory themselves; pass `create=True` for the
    cases that need it to exist first. Names are suffixed to keep them unique
    unless `unique=False` asks for the name verbatim. The test's stash holds the
    paths handed out, under `SCRATCH_PATHS`.
    """
    created: list[Path] = []
    request.node.stash[SCRATCH_PATHS] = created

    def _scratch_dir(name: str, *, unique: bool = True, create: bool = False) -> Path:
        if unique:
            name = Lore.generate_random_name(name)
        path = scratch_base / name
        created.append(path)
        if create:
            path.mkdir(parents=True, exist_ok=True)
        return path

    yield _scratch_dir

    if keep_test_data:
        return
    for path in reversed(created):
        remove_tree(path, label="scratch directory")


@pytest.fixture(scope="function")
def global_dir_name(scratch_base, keep_test_data):
    path = str(scratch_base / Lore.generate_random_name("lore_global"))
    logger.info(f"Setting global directory for test to {path}")
    os.makedirs(path)

    yield path

    if not keep_test_data:
        # Torn down after new_lore_repo, which depends on this fixture, so the
        # repositories are gone before the shared stores they were using.
        remove_tree(path, label="global directory")


@pytest.fixture(scope="function")
def lore_subprocess_env(global_dir_name):
    """Environment for spawning Lore as a subprocess outside the `Lore` wrapper.

    Use this when a test needs to spawn the Lore binary directly, such as when
    killing a process mid-operation or reading streaming output. The returned
    environment isolates the command to this test's global directory and
    credentials.

    For commands run through a `Lore` instance, use `repo.sandboxed_env()`
    instead, which includes repository-specific environment variables and
    names the service executable when `LORE_USE_SERVICE` is set.
    """
    return lore_test_env(global_dir_name)


def _wait_for_service_ready(service_process, log_path: Path, timeout=30):
    """Block until the service reports that it has bound its socket.

    The service prints one line once it accepts connections, and that line is
    what is waited for. Probing with a command would not do: a command that
    finds no service now starts one of its own, which would race the service
    being waited for and could leave the winner running in the wrong directory.
    """
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        if service_process.poll() is not None:
            pytest.fail(
                "Lore service process exited during startup with code "
                f"{service_process.returncode}: {log_path.read_text(errors='replace')}"
            )
        if LORE_SERVICE_LISTENING_MESSAGE in log_path.read_text(errors="replace"):
            return
        sleep(0.1)
    pytest.fail("Timed out waiting for Lore background service to accept connections")


class TrackedServices:
    def __init__(
        self,
        lore_executable_path: str,
        lore_subprocess_env: dict[str, str],
        global_dir_name: str,
    ):
        self.lore_executable_path = lore_executable_path
        self.lore_subprocess_env = lore_subprocess_env
        self.global_dir_name = global_dir_name
        self.service_processes: dict[str | None, subprocess.Popen | None] = {}
        # The file each service's output goes to, kept after the service ends so
        # that a test can read what it printed as it stopped.
        self.output_paths: dict[str | None, Path] = {}

    def start(self, directory: str | None = None, debug: bool = False):
        """Starts the service, optionally with a chosen working directory, and with
        its debug log lines in its output when `debug` is set. The service shares
        the test's isolated global config so shared stores it creates land where
        the client looks for them."""
        process, log_path = self.launch(directory, debug)
        _wait_for_service_ready(process, log_path)

        return process

    def launch(self, directory: str | None = None, debug: bool = False):
        """Starts the service as `start` does without waiting for it to accept
        connections, for a test that does not expect it to become ready. Returns
        the process and the file its output goes to."""
        assert self.service_processes.get(directory) is None

        env = self.lore_subprocess_env.copy()

        # Redirected to a file rather than a pipe: the readiness line is read
        # from it, and a pipe nobody drains would stall a service that outlives
        # the wait. It also keeps the service's output for a failing test.
        log_path = Path(self.global_dir_name) / (
            f"lore-service-{len(self.service_processes)}.log"
        )
        command_args = [self.lore_executable_path, "service", "run"]
        if debug:
            command_args.append("--debug")
        logger.info("Executing Lore service command: %s", command_args)
        with open(log_path, "w") as log_file:
            process = subprocess.Popen(
                command_args,
                cwd=directory,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=log_file,
                stderr=subprocess.STDOUT,
                **ends_with_launcher(),
                # A group of its own on Windows, so that a console signal sent to
                # the service reaches it alone rather than the test run as well.
                **(
                    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
                    if sys.platform == "win32"
                    else {}
                ),
            )
        # Tracked before any wait, so that a service which fails to become ready
        # is still ended when the test does rather than outliving the run.
        self.service_processes[directory] = process
        self.output_paths[directory] = log_path

        return process, log_path

    def terminate(self, directory: str | None = None):
        process = self.service_processes.get(directory)
        if process is None:
            return
        # Ask before waiting. Without this the wait below had nothing to wait
        # for -- the service was never told to stop -- so it burned its whole
        # timeout and reached the kill every time, and each service test paid
        # ten seconds to end. Already-exited processes are handled by
        # send_signal, which polls first and does nothing if the process is
        # gone.
        #
        # Asked to stop rather than ended outright, so that it closes its SWFS
        # mounts on the way out: one ended without closing them leaves them to the
        # driver, which keeps it from unloading. `lore service run` handles SIGTERM
        # and SIGINT, and Ctrl-C and Ctrl-Break on Windows, by quitting the service,
        # which then stops as `lore service stop` would have it: see
        # `handle_service_run` in lore-client/src/cli/commands/service.rs. On
        # Windows `terminate()` is TerminateProcess, so the request there is
        # Ctrl-Break, which reaches the service alone because it runs in a process
        # group of its own. Waited on for long enough to close a mount, which SWFS
        # bounds at 10 seconds.
        running = process.poll() is None
        if sys.platform == "win32":
            process.send_signal(signal.CTRL_BREAK_EVENT)
        else:
            process.terminate()
        try:
            process.wait(timeout=30)
            # A service that stopped exits 0. Anything else after the request
            # means the signal ended it outright, before it closed its mounts.
            if running and process.returncode != 0:
                logger.error(
                    "Lore service exited with %s when asked to stop, rather than "
                    "stopping: its SWFS mounts were not closed",
                    process.returncode,
                )
        except subprocess.TimeoutExpired:
            logger.warning("Lore service did not exit on terminate, killing it")
            process.kill()
            try:
                # Reap it rather than leave a zombie for the rest of the
                # session. Bounded, because on Windows kill() is the same
                # TerminateProcess that has just failed to take effect.
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                logger.error("Lore service survived being killed, leaving it")
        self.service_processes[directory] = None

    def terminate_all(self):
        for key in list(self.service_processes.keys()):
            self.terminate(key)


# How long a `lore_service_runner` teardown waits for the processes that hold the claim on
# the service socket to let it go.
SERVICE_SOCKET_RELEASE_TIMEOUT = 30.0


@pytest.fixture(
    scope="function",
    params=[
        pytest.param(
            None,
            marks=[
                pytest.mark.skipif(
                    not service_supported(),
                    reason="Service not supported on " + platform.system(),
                ),
                pytest.mark.xdist_group("lore_service"),
            ],
        )
    ],
)
def lore_service_runner(lore_executable_path, lore_subprocess_env, global_dir_name):
    """Provides a utility able to start the Lore service process, and cleans up any un-terminated service when the test
    ends.
    Automatically marks any test using this as skipped if services aren't supported and as part of the lore_service
    xdist_group"""
    tracked_services = TrackedServices(
        lore_executable_path, lore_subprocess_env, global_dir_name
    )

    yield tracked_services

    tracked_services.terminate_all()
    _free_the_service_socket(lore_executable_path, global_dir_name)


def _free_the_service_socket(lore_executable_path: str, global_dir_name: str):
    """Stops services on this process's socket until no process holds its claim, so that the
    next test, which shares the socket, finds no process that has claimed it. A service that has
    claimed the socket can start to listen after the test has ended, and `stop_lore_service`
    reaches it only then. Where a process still holds the claim
    `SERVICE_SOCKET_RELEASE_TIMEOUT` seconds after this check starts, reports an error at the
    teardown of that test, so the error names the test that left it. A stop that does not return
    is bounded only by the per-test timeout."""
    socket_name = os.environ[LORE_SERVICE_SOCKET_VAR]
    deadline = monotonic() + SERVICE_SOCKET_RELEASE_TIMEOUT
    while service_claim_is_held(socket_name):
        if monotonic() >= deadline:
            pytest.fail(
                f"A process still holds the claim on the Lore service socket {socket_name} "
                f"{SERVICE_SOCKET_RELEASE_TIMEOUT:.0f} seconds after the test's services were stopped"
            )
        stop_lore_service(lore_executable_path, global_dir_name)
        sleep(0.1)


@pytest.fixture(scope="function")
def background_lore_service(lore_service_runner):
    """Automatically starts a Lore service process using the service runner
    before the test begins"""
    yield lore_service_runner.start()


@pytest.fixture(scope="session", autouse=True)
def lore_service_socket():
    """Give this run a service socket of its own, so it neither disturbs a
    service the developer is using nor collides with another run.

    Set on the test process's own environment because every Lore command and
    every service in the suite is started from a copy of it, including the
    services a command starts on its own. Under xdist each worker is its own
    process and so gets its own socket.

    A service claims the socket name with a lock file beside it, which it
    leaves in place when it exits, so the run removes its own at the end."""
    socket_name = f"lore_service-test-{uuid.uuid4().hex[:12]}"
    logger.info("Using Lore service socket %s for this run", socket_name)
    os.environ[LORE_SERVICE_SOCKET_VAR] = socket_name

    yield socket_name

    del os.environ[LORE_SERVICE_SOCKET_VAR]
    remove_service_claim(socket_name)


# The executable a test relayed to the shared service names for starting one: a
# path that does not exist, so the failure to start it says what happened.
SHARED_SERVICE_GONE = "/the-shared-lore-service-of-this-run-stopped"


@pytest.fixture(autouse=True)
def _relays_to_the_shared_service(request, monkeypatch):
    """Carries out every command of the test in the service named by
    `LORE_TEST_SERVICE_SOCKET`, one started before the run and shared by every
    test in it.

    A test that manages a service of its own, through `lore_service_runner`,
    keeps it and this run's socket, and a test marked `runs_in_process` keeps
    its commands in their own process. The executable named for starting a
    service does not exist, so a command that finds the shared service gone
    fails rather than starting one of its own. Naming none would not do: a
    command in a virtual clone, and `lore service start`, then start one from
    the `lore` that ran them. Each call carries the test's global and auth
    paths, which the service reads in place of its own.
    """
    if _relayed_to_the_shared_service(request):
        monkeypatch.setenv("LORE_USE_SERVICE", "1")
        monkeypatch.setenv(
            LORE_SERVICE_SOCKET_VAR, os.environ[LORE_TEST_SERVICE_SOCKET_VAR]
        )
        monkeypatch.setenv("LORE_SERVICE_EXECUTABLE", SHARED_SERVICE_GONE)


def _relayed_to_the_shared_service(request) -> bool:
    """Whether the shared service carries out the test's commands."""
    return bool(
        os.environ.get(LORE_TEST_SERVICE_SOCKET_VAR)
        and "lore_service_runner" not in request.fixturenames
        and request.node.get_closest_marker("runs_in_process") is None
    )


@pytest.fixture(autouse=True)
def _forces_the_vfs_only_where_the_shared_service_serves(request, monkeypatch):
    """Keeps `LORE_TEST_VFS` in force only for a test whose commands the shared
    service carries out, as only a service mounts a virtual clone, and that does
    not choose its repositories' VFS itself.

    A test that manages a service of its own stops and starts it, which takes
    its virtual clones with it, and a test marked `runs_in_process` reaches no
    service. A test marked `own_vfs` asserts on what the VFS it names, or the
    lack of one, does.
    """
    if os.environ.get(LORE_TEST_VFS_VAR) and (
        not _relayed_to_the_shared_service(request)
        or request.node.get_closest_marker("own_vfs") is not None
    ):
        monkeypatch.delenv(LORE_TEST_VFS_VAR)


@pytest.fixture(scope="function")
def stops_background_services(lore_service_runner):
    """Leaves no service running for a test whose commands must start one, and
    stops whatever they started once the test ends.

    Takes the service runner so that the test is skipped where services aren't
    supported and joins the xdist_group that keeps service tests apart: this
    run has one socket, so two such tests at once would still fight over the
    same service."""
    stop_lore_service(
        lore_service_runner.lore_executable_path, lore_service_runner.global_dir_name
    )

    yield

    stop_lore_service(
        lore_service_runner.lore_executable_path, lore_service_runner.global_dir_name
    )


@pytest.fixture(scope="session")
def lore_executable_path(request):
    """
    Validates and returns the path of the Lore executable
    """
    return _lore_executable_path(request.config)


def _build_dir(choice: str) -> Path | None:
    """The directory that `choice`, a value of `--lore-client-binary` or `--lore-server-binary`,
    names in the target directory (`_cargo_target_dir`): `debug` and `release` name that
    directory, where the `dev` and `release` profiles build, `scripts/build-both.py` on `dev`
    among them. None for any other value, which is a path."""
    if choice in ("debug", "release"):
        return _cargo_target_dir() / choice
    return None


def _binary_path(choice: str, name: str) -> str:
    """The path that `choice`, a value of `--lore-client-binary` or `--lore-server-binary`, names
    for the binary `name` (`lore` or `loreserver`, with `.exe` on Windows): the binary in the
    directory `_build_dir` gives, else `choice` itself, a path."""
    executable = f"{name}.exe" if sys.platform == "win32" else name
    build_dir = _build_dir(choice)
    return choice if build_dir is None else str(build_dir / executable)


@functools.cache
def _cargo_target_dir() -> Path:
    """The target directory of the repository's builds: the one `cargo metadata` reports, run in
    the repository's root, which reads `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` and a
    `build.target-dir` in a cargo configuration file. Where cargo can't be run, the first of the
    two variables set, from the repository's root, else `target` there."""
    try:
        out = subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps"],
            cwd=REPOSITORY_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=True,
        ).stdout
        return Path(json.loads(out)["target_directory"])
    except (OSError, subprocess.CalledProcessError):
        named = os.environ.get("CARGO_TARGET_DIR") or os.environ.get(
            "CARGO_BUILD_TARGET_DIR"
        )
        return REPOSITORY_ROOT / (named or "target")


def _resolved_client_path(config) -> str:
    """The path of the Lore executable under test, whether or not a file is there: the one
    `LORE_EXECUTABLE_PATH` names, else the one `--lore-client-binary` names, resolved."""
    executable_path = os.getenv("LORE_EXECUTABLE_PATH") or _binary_path(
        config.getoption("--lore-client-binary"), "lore"
    )
    return str(Path(executable_path).resolve())


def _lore_executable_path(config) -> str:
    """The Lore executable under test (`_resolved_client_path`), exiting the run if there is
    none."""
    executable_path = _resolved_client_path(config)
    logger.debug("lore client executable path: %s", executable_path)
    if not os.path.exists(executable_path):
        pytest.exit(
            f"Lore executable at the given path: {executable_path} does not exist."
            "If you're not intending to test against locally built binaries, "
            "set either LORE_EXECUTABLE_PATH to your Lore executable path,"
            " or pass the path via --lore-client-binary when invoking tests."
        )

    return executable_path


@pytest.fixture(scope="session")
def lore_server_executable_path(request):
    """
    Validates and returns the path of the Lore Server executable
    """
    return _lore_server_executable_path(request.config)


def _resolved_server_path(config) -> str:
    """The path of the Lore server executable under test, whether or not a file is there: the one
    `LORE_SERVER_EXECUTABLE_PATH` names, as given, else the one `--lore-server-binary` names,
    resolved."""
    named = os.getenv("LORE_SERVER_EXECUTABLE_PATH")
    if named:
        return named
    return str(
        Path(
            _binary_path(config.getoption("--lore-server-binary"), "loreserver")
        ).resolve()
    )


def _lore_server_executable_path(config) -> str:
    """The Lore server executable under test (`_resolved_server_path`), exiting the run if a
    binary option names none."""
    executable_path = _resolved_server_path(config)
    if not os.getenv("LORE_SERVER_EXECUTABLE_PATH"):
        logger.debug("lore server executable path: %s", executable_path)
        if not os.path.exists(executable_path):
            pytest.exit(
                f"Lore server executable at the given path: {executable_path} does not exist."
                "If you're not intending to test against locally built binaries, "
                "set either LORE_SERVER_EXECUTABLE_PATH to your Lore executable path,"
                " or pass the path via --lore-server-binary when invoking tests."
            )

    return executable_path


def _library_path(config) -> str:
    """The path of `liblore` the C API tests load: the one `LORE_LIBRARY_PATH`
    names, else the one beside the client binary the run uses
    (`_resolved_client_path`), which is where a build of the client and of
    `lore-capi` puts both."""
    from lore_ffi import library_filename

    library_path = os.getenv("LORE_LIBRARY_PATH") or str(
        Path(_resolved_client_path(config)).parent / library_filename()
    )
    return str(Path(library_path).resolve())


@pytest.fixture(scope="session")
def lore_library_path(request):
    """
    Locates the public Lore C API library (`liblore`) for tests that need to
    observe API-level behavior the CLI does not surface (`_library_path`). Exits
    the run where `liblore` is looked for beside a client binary that doesn't
    exist (`_lore_executable_path`). Skips if there is none, or fails where the
    run expects the one a build with `test-util` wrote (`artifact_variant.EXPECTS_TEST_UTIL`). Returns the path
    rather than a loaded library: tests drive it out of process via
    `auth_user_info_capi`.
    """
    if not os.getenv("LORE_LIBRARY_PATH"):
        _lore_executable_path(request.config)
    library_path = _library_path(request.config)
    if not os.path.exists(library_path) and os.environ.get(EXPECTS_TEST_UTIL):
        pytest.fail(f"Lore library not found at {library_path}")
    if not os.path.exists(library_path):
        pytest.skip(
            f"Lore library not found at {library_path}; "
            "set LORE_LIBRARY_PATH to run C API tests"
        )

    return library_path


def _check_built_with_test_util(config):
    """Where the run expects the artifacts a build with `test-util` wrote
    (`artifact_variant.EXPECTS_TEST_UTIL`), as `scripts/build-both.py` runs
    the smoke suite, ends the session unless the `lore`, `loreserver` and
    `liblore` it resolved carry the mark of `test-util`, whichever option or
    variable named them.

    Once, by the process running the session, before it starts anything:
    xdist starts its workers after this. It reads the three files as they are
    then, and doesn't guard against a build that replaces one while the
    session runs.
    """
    if not os.environ.get(EXPECTS_TEST_UTIL) or hasattr(config, "workerinput"):
        return
    resolved = (
        _resolved_client_path(config),
        _resolved_server_path(config),
        _library_path(config),
    )
    unmarked = [path for path in resolved if lacks_test_util_mark(path)]
    if unmarked:
        pytest.exit(
            f"{EXPECTS_TEST_UTIL} is set, but these are missing or weren't built with "
            "test-util: "
            + ", ".join(unmarked),
            returncode=pytest.ExitCode.USAGE_ERROR,
        )


@pytest.fixture(scope="session")
def lore_remote_url(request, lore_main_server_ports):
    """
    Validates and returns the Lore remote URL.
    If --lore-remote-url is set explicitly, it wins (client URL override only;
    the launched server still uses ports resolved by lore_main_server_ports).
    Otherwise the URL is composed from resolved ports. When --use-grpc is
    passed, the URL uses the grpc:// scheme and gRPC port.
    """
    override = request.config.getoption("--lore-remote-url")
    if override is not None:
        remote_url = override
    elif request.config.getoption("--use-grpc"):
        remote_url = f"grpc://127.0.0.1:{lore_main_server_ports['grpc']}"
    else:
        remote_url = f"lore://127.0.0.1:{lore_main_server_ports['quic']}"
    remote_url = remote_url if remote_url.endswith("/") else remote_url + "/"
    # The CLI no longer reads this; it is the harness's own record of which server the
    # session is running against, which `Lore` reads back to build full repository URLs.
    os.environ["LORE_REMOTE_URL"] = remote_url
    return remote_url


@pytest.fixture(scope="session")
def lore_grpc_target(request, lore_main_server_ports):
    """`host:port` of the main loreserver's public gRPC endpoint, for tests that
    call an RPC the CLI does not expose."""
    host = request.config.getoption("--lore-server-hostname")
    return f"{host}:{lore_main_server_ports['grpc']}"


def _local_server_disabled(config) -> bool:
    """Whether the run launches no main loreserver of its own."""
    return config.getoption("--disable-local-server") or config.getoption(
        "--disable-auto-server"
    )


@pytest.fixture(scope="session")
def launches_main_server(request, tmp_path_factory) -> bool:
    """Whether this process launches the main loreserver.

    With the local server disabled, none does. Without xdist, this process does.
    Under xdist, every worker shares one server, which
    the first worker to set this fixture up launches: it claims the launch by
    creating `lore_server.claim` in the shared directory, and the others wait
    for the ports it publishes. A worker named in advance would not do: a worker
    whose tests are all skipped, or that is given none, sets up no session
    fixture, and the others would wait for a server nobody launches. The shared
    directory is the controller's basetemp, which every session starts empty,
    so no claim is left from an earlier one.
    """
    if _local_server_disabled(request.config):
        return False
    if _get_worker_id(request) is None:
        return True
    claim = _get_shared_tmp_dir(tmp_path_factory) / "lore_server.claim"
    try:
        os.close(os.open(claim, os.O_CREAT | os.O_EXCL | os.O_WRONLY))
    except FileExistsError:
        return False
    return True


@pytest.fixture(scope="session")
def lore_main_server_ports(request, tmp_path_factory, launches_main_server):
    """Resolve the main loreserver's {quic, grpc, http, internal} ports.

    For each port: if its CLI option was explicitly passed, use that value;
    otherwise allocate one with `allocate_free_port`. Under pytest-xdist, the
    worker that launches the server resolves them and publishes them via
    lore_server_info.json, so the other workers connect to the ports it
    actually launched on.
    """
    cli_values = {
        "quic": request.config.getoption("--lore-remote-quic-port"),
        "grpc": request.config.getoption("--lore-remote-grpc-port"),
        "http": request.config.getoption("--lore-remote-http-port"),
        "internal": request.config.getoption("--lore-remote-internal-port"),
    }

    def resolve_locally():
        # QUIC (UDP) and GRPC (TCP) run on the same port number by convention —
        # the protocols don't collide, and lore:// URLs in several places use
        # the GRPC__PORT env var expecting it to equal the QUIC port. Keep
        # the convention: if neither is set via CLI, allocate one port and
        # share it.
        cli_quic = cli_values["quic"]
        cli_grpc = cli_values["grpc"]
        if cli_quic is None and cli_grpc is None:
            shared = allocate_free_port()
            quic = grpc = shared
        elif cli_quic is None:
            quic = grpc = int(cli_grpc)
        elif cli_grpc is None:
            quic = grpc = int(cli_quic)
        else:
            quic = int(cli_quic)
            grpc = int(cli_grpc)
        return {
            "quic": quic,
            "grpc": grpc,
            "http": (
                int(cli_values["http"])
                if cli_values["http"] is not None
                else allocate_free_port()
            ),
            "internal": (
                int(cli_values["internal"])
                if cli_values["internal"] is not None
                else allocate_free_port()
            ),
        }

    # With the local server disabled, no worker publishes ports to wait for.
    if _local_server_disabled(request.config) or _get_worker_id(request) is None:
        return resolve_locally()

    info_path = _get_shared_tmp_dir(tmp_path_factory) / "lore_server_info.json"

    if launches_main_server:
        # A launch that fails before it starts says so, so the other workers
        # report the failure rather than time out waiting for it.
        try:
            return resolve_locally()
        except Exception:
            info_path.write_text(json.dumps({"status": "failed"}))
            raise

    # Fast path: if all four ports are CLI-supplied, every worker can compute
    # the same values from CLI args alone — no cross-worker port discovery
    # needed. The server-readiness wait still happens later in
    # auto_lore_local_server, where it benefits from generate_server_config's
    # setup (key copy / openssl) as buffer time before its own polling clock
    # starts.
    if all(v is not None for v in cli_values.values()):
        return resolve_locally()

    # Dynamic-allocation mode: the other workers must wait for the launching
    # worker to publish the ports it actually picked, since they can't predict
    # them.
    for _ in range(30):
        if info_path.exists():
            try:
                info = json.loads(info_path.read_text())
            except json.JSONDecodeError:
                sleep(1)
                continue
            if info.get("status") == "failed":
                pytest.fail("Lore server failed to start on the worker launching it")
            if info.get("status") == "running" and "ports" in info:
                return info["ports"]
        sleep(1)
    pytest.fail(
        "Timed out waiting for the Lore server's ports from the worker launching it"
    )


@pytest.fixture(scope="session")
def lore_local_server_config(
    request, tmp_path_factory, lore_main_server_ports, launches_main_server
):
    # remove_when_done=False: under xdist this server belongs to the worker that
    # launched it but serves every worker, so it is still in use when that
    # worker's session ends. The controller's sweep takes its root once all of
    # them have stopped.
    try:
        return generate_server_config(
            request, tmp_path_factory, lore_main_server_ports, remove_when_done=False
        )
    except Exception:
        # As in lore_main_server_ports: the other workers report the failure
        # rather than time out waiting for the launch.
        if launches_main_server and _get_worker_id(request) is not None:
            info_path = _get_shared_tmp_dir(tmp_path_factory) / "lore_server_info.json"
            info_path.write_text(json.dumps({"status": "failed"}))
        raise


@pytest.fixture(autouse=True, scope="session")
def auto_lore_local_server(
    request,
    lore_local_server_config,
    lore_server_executable_path,
    tmp_path_factory,
    lore_main_server_ports,
    launches_main_server,
):
    """
    Runs loreserver locally.

    Under pytest-xdist, the worker that claimed the launch (see
    launches_main_server) launches the server and writes a status file; the
    other workers block in lore_main_server_ports until that file appears.
    The xdist controller's pytest_sessionfinish hook handles teardown after
    all workers complete. Without xdist, the fixture owns the server's full
    lifecycle.
    """
    if _local_server_disabled(request.config):
        yield
        return

    if _get_worker_id(request) is None:
        (server_root, server_env) = lore_local_server_config
        yield from lore_local_server(
            server_root, server_env, lore_server_executable_path
        )
        return

    shared_tmp = _get_shared_tmp_dir(tmp_path_factory)
    info_path = shared_tmp / "lore_server_info.json"

    if launches_main_server:
        # Primary: launch server, publish readiness + ports in one write.
        (server_root, server_env) = lore_local_server_config
        try:
            server_proc, server_log_path, server_log_fd = launch_lore_server(
                server_root,
                server_env,
                lore_server_executable_path,
                outlives_launcher=True,
            )
            ends_with_session(server_proc.pid)
            info_path.write_text(
                json.dumps(
                    {
                        "status": "running",
                        "pid": server_proc.pid,
                        "log_path": str(server_log_path),
                        "ports": lore_main_server_ports,
                    }
                )
            )
        except Exception:
            info_path.write_text(json.dumps({"status": "failed"}))
            raise
        yield
        # Do NOT kill here — controller's pytest_sessionfinish handles it.
        server_log_fd.close()
    else:
        # Secondary: wait for the shared server to be ready before tests start.
        # In dynamic-allocation mode, lore_main_server_ports already blocked
        # until ports were published, so this poll typically returns instantly.
        # In fast-path (all CLI ports set), this is the only wait — and it
        # runs *after* lore_local_server_config has done its file-copy /
        # keygen work, giving the launching worker buffer time before this
        # clock starts.
        for _ in range(30):
            if info_path.exists():
                try:
                    info = json.loads(info_path.read_text())
                except json.JSONDecodeError:
                    sleep(1)
                    continue
                if info.get("status") == "failed":
                    pytest.fail(
                        "Lore server failed to start on the worker launching it"
                    )
                if info.get("status") == "running":
                    break
            sleep(1)
        else:
            pytest.fail(
                "Timed out waiting for the worker launching the Lore server to start it"
            )
        yield


# Names the directory the suite stands in for the machine's Lore settings with,
# so that a test can tell it apart from a developer's own.
MACHINE_SETTINGS_PREFIX = "lore_machine_settings_"


def _sandbox_machine_settings(config):
    """Keeps the machine's Lore settings and credentials, and the user's log file, out of
    this run.

    A developer who turns the service on for their own use — `[service]
    use_automatically` and an executable, in the user-level config — would
    otherwise have every command in the suite carried out by that service, which
    knows nothing of the fixture the test set up. Measured on the Rust side, that
    is most of a crate's tests failing at once; here it reaches anything invoking
    Lore that is not a `Lore` object, whose own environment already isolates.

    The token store is the machine's too. A command started from this
    environment rather than a test's would otherwise read and write the
    developer's credentials and OS keyring, which every run on the machine
    shares.

    These are set on this process's environment, since every subprocess in the
    suite starts from a copy of it, and the tests that load `liblore` in process
    read it directly with no environment of their own to isolate them.

    A test that wants the service turns it back on in its own environment, which
    is a copy of this one — see `LORE_SERVICE_ENVIRONMENT`. Under xdist each
    worker configures separately and so gets a directory of its own. That also
    keeps two workers from creating the token store's key at the same time:
    nothing locks the store from reading the key to writing a new one.
    """
    os.environ["LORE_USE_SERVICE"] = "0"
    # Every command, and every service the run starts, would otherwise append its debug lines to
    # the user's log file, which grows by gigabytes over a run and which nothing in the run reads.
    # A run that sets the variable keeps its setting.
    os.environ.setdefault("LORE_LOG_FILE", "0")
    # Not the per-test global directory, which each `Lore` sets for itself. This
    # one stands in for the machine's, so that reading it finds a config no
    # developer wrote rather than theirs.
    machine_settings = tempfile.mkdtemp(prefix=MACHINE_SETTINGS_PREFIX)
    config.add_cleanup(lambda: shutil.rmtree(machine_settings, ignore_errors=True))
    os.environ["LORE_GLOBAL_PATH"] = machine_settings
    # The token store and its key go beside it, as `lore_test_env` keeps each
    # test's.
    os.environ["LORE_AUTH_PATH"] = machine_settings
    os.environ["LORE_AUTH_STORE"] = "fallback"
    logger.info("Standing in for the machine's Lore settings with %s", machine_settings)


def _interrupt(signum, frame):
    """Ends the run as Ctrl+C does, so that its cleanups run."""
    raise KeyboardInterrupt


def _interrupt_on_termination(config):
    """Ends the run as Ctrl+C does on SIGTERM or SIGHUP, so that its cleanups
    stop what outlives the process that launched it: the shared service, and the
    server every xdist worker shares. Only the process running the session: a
    worker that ends takes what it launched with it."""
    if hasattr(config, "workerinput"):
        return
    for name in ("SIGTERM", "SIGHUP"):
        if hasattr(signal, name):
            signal.signal(getattr(signal, name), _interrupt)


def _interrupt_on_ctrl_break():
    """Ends the run as Ctrl+C does on Ctrl+Break, in every process of the run, as
    Ctrl+C reaches every one. On Windows a run in a process group of its own takes
    no Ctrl+C, and Ctrl+Break is what interrupts it."""
    if hasattr(signal, "SIGBREAK"):
        signal.signal(signal.SIGBREAK, _interrupt)


def _start_shared_service(config):
    """Starts the service `LORE_TEST_SHARED_SERVICE` asks for, from the build
    under test, names it in `LORE_TEST_SERVICE_SOCKET` for the run, and stops it
    when the run ends.

    Started once, by the process running the session: xdist starts its workers
    after this, and each inherits the variable rather than starting a service of
    its own. A run that already names a service in `LORE_TEST_SERVICE_SOCKET`
    uses that one. The socket name is generated, so that runs proceed side by
    side.

    A run ended by Ctrl+C, Ctrl+Break, SIGTERM or SIGHUP stops the service in its
    cleanups. One killed outright leaves that to the kernel, which
    `ends_with_launcher` asks on Linux.
    """
    if (
        not os.environ.get(LORE_TEST_SHARED_SERVICE_VAR)
        or os.environ.get(LORE_TEST_SERVICE_SOCKET_VAR)
        or hasattr(config, "workerinput")
    ):
        return
    service_dir = tempfile.mkdtemp(prefix="lore_shared_service_")
    config.add_cleanup(lambda: shutil.rmtree(service_dir, ignore_errors=True))
    socket_name = f"lore_service-shared-{uuid.uuid4().hex[:12]}"
    env = lore_test_env(service_dir)
    env[LORE_SERVICE_SOCKET_VAR] = socket_name
    services = TrackedServices(_lore_executable_path(config), env, service_dir)
    config.add_cleanup(lambda: remove_service_claim(socket_name))
    config.add_cleanup(services.terminate_all)
    services.start(service_dir)
    os.environ[LORE_TEST_SERVICE_SOCKET_VAR] = socket_name
    config.add_cleanup(lambda: os.environ.pop(LORE_TEST_SERVICE_SOCKET_VAR, None))
    logger.info("Relaying the run to the Lore service on socket %s", socket_name)


def pytest_configure(config):
    """Register the session cleanup plugin early so its pytest_sessionfinish
    hook fires on the controller process."""
    _check_built_with_test_util(config)
    _sandbox_machine_settings(config)
    _interrupt_on_termination(config)
    _interrupt_on_ctrl_break()
    _start_shared_service(config)
    config.pluginmanager.register(_SessionCleanup(), "lore_session_cleanup")
    _check_xdist_groups(config)
    _start_slow_tests_first(config)
    config.addinivalue_line(
        "markers", "regression: mark tests that don't run on every CI"
    )
    config.addinivalue_line(
        "markers",
        "verified_volume(on_tmpfs=True): make the test's global directory and scratch paths on a "
        "file system Lore verifies as local and durable, as a move of the external root needs, or "
        "on a tmpfs where the binaries are built with test-util and on_tmpfs is true",
    )
    config.addinivalue_line(
        "markers",
        "runs_in_process(reason): keep the test's commands in their own process when "
        "LORE_TEST_SERVICE_SOCKET relays the rest of the run to a service",
    )
    config.addinivalue_line(
        "markers",
        "own_vfs(reason): keep the VFS the test names, or none, when LORE_TEST_VFS "
        "names one for every repository of the run",
    )
    config.addinivalue_line(
        "markers",
        "bug_reproduction: mark tests that are known to fail and are a reproduction of a bug",
    )


def pytest_xdist_auto_num_workers():
    """The workers `-n auto` and `-n logical` start: `RUST_TEST_THREADS` where it is a positive
    number and `PYTEST_XDIST_AUTO_NUM_WORKERS` isn't set, else xdist's own answer."""
    threads = os.environ.get("RUST_TEST_THREADS", "")
    if "PYTEST_XDIST_AUTO_NUM_WORKERS" in os.environ or not threads.isdecimal():
        return None
    return int(threads) or None


def _xdist_group(item):
    """The xdist group of `item`, its `xdist_group` names joined as xdist joins them, or `None`."""
    names = {
        str(mark.args[0] if mark.args else mark.kwargs.get("name", "default"))
        for mark in item.iter_markers("xdist_group")
    }
    return "_".join(sorted(names)) if names else None


def _check_xdist_groups(config):
    """In a run on xdist workers under `--dist loadgroup`, fails the run where the tests of one
    `xdist_group` report from more than one worker: each worker names the group on the reports of
    a grouped test, xdist names the worker, and the controller checks them once the run ends. A
    worker that crashes hands the rest of its group to another, so a run in which one crashed also
    reports the group it ran."""
    if hasattr(config, "workerinput"):
        config.pluginmanager.register(_XdistGroupStamp(), "lore_xdist_group_stamp")
    elif config.getoption("dist", "no") == "loadgroup":
        config.pluginmanager.register(_XdistGroupCheck(), "lore_xdist_group_check")


class _XdistGroupStamp:
    """Names, on each report of a test in an `xdist_group`, the group."""

    @pytest.hookimpl(wrapper=True)
    def pytest_runtest_makereport(self, item):
        report = yield
        group = _xdist_group(item)
        if group is not None:
            report.lore_xdist_group = group
        return report


class _XdistGroupCheck:
    """Gathers, on the controller, the workers each `xdist_group` reported from, and fails the run
    where a group reported from more than one."""

    def __init__(self):
        self.workers = collections.defaultdict(set)
        self.split = {}

    def pytest_runtest_logreport(self, report):
        group = getattr(report, "lore_xdist_group", None)
        if group is not None:
            self.workers[group].add(report.worker_id)

    def pytest_sessionfinish(self, session):
        self.split = {
            group: sorted(workers)
            for group, workers in self.workers.items()
            if len(workers) > 1
        }
        if self.split and session.exitstatus == pytest.ExitCode.OK:
            session.exitstatus = pytest.ExitCode.TESTS_FAILED

    def pytest_terminal_summary(self, terminalreporter):
        if not self.split:
            return
        terminalreporter.write_sep(
            "=", "xdist groups whose tests ran on more than one worker", red=True
        )
        for group, workers in sorted(self.split.items()):
            terminalreporter.write_line(f"{group}: {', '.join(workers)}")


def _start_order(items):
    """`items` in the order a run on xdist workers starts them: first the units that hold a test
    marked `slow`, then the others by their count of tests, most first. A unit is the tests of one
    `xdist_group`, or a test in none, as xdist divides a run under `--dist loadgroup`. Units of one
    rank keep the order they first appear in, and the tests of a unit keep theirs."""
    units = {}
    for item in items:
        units.setdefault(_xdist_group(item) or item.nodeid, []).append(item)
    ranked = sorted(
        units.values(),
        key=lambda unit: (
            not any(item.get_closest_marker("slow") for item in unit),
            -len(unit),
        ),
    )
    return [item for unit in ranked for item in unit]


def _start_slow_tests_first(config):
    """On each xdist worker of a run under `--dist loadgroup`, puts the collection in
    `_start_order`, after the hooks that deselect by keyword, marker and `--deselect`. xdist hands
    out the units in the order of the collection, as `--no-loadscope-reorder` asks, so a slow test
    starts as the run starts rather than at its end. A run without xdist workers keeps the
    collection's order: its one process runs the tests one after another, so their order doesn't
    change how long it takes."""
    if hasattr(config, "workerinput") and config.getoption("loadgroup", False):
        config.pluginmanager.register(_SlowTestsFirst(), "lore_slow_tests_first")


class _SlowTestsFirst:
    """Puts a worker's collection in `_start_order`."""

    @pytest.hookimpl(trylast=True)
    def pytest_collection_modifyitems(self, items):
        items[:] = _start_order(items)


def pytest_collection_modifyitems(config, items):
    """A bug_reproduction test reproduces a known, unfixed bug, so it is expected
    to fail. Mark it xfail(strict): the failure is the known state (reported as
    xfail, not a suite failure), and if it ever passes the bug is fixed and the
    strict xpass fails the run so the marker gets removed."""
    for item in items:
        if item.get_closest_marker("bug_reproduction"):
            item.add_marker(
                pytest.mark.xfail(
                    reason="bug_reproduction: known unfixed bug", strict=True
                )
            )


def _hdiutil_volume(scratch_dir, name: str, file_system: str, size: str):
    """A volume of `file_system` mounted for the test from a disk image made with hdiutil, or a
    skip where hdiutil can't make one."""
    if sys.platform != "darwin":
        pytest.skip("the volume is made with hdiutil, which only macOS has")
    image = scratch_dir(f"{name}_image", create=True) / "volume.dmg"
    mount = scratch_dir(name, create=True)
    for command in (
        [
            "hdiutil",
            "create",
            "-size",
            size,
            "-fs",
            file_system,
            "-volname",
            "LoreTest",
            str(image),
        ],
        ["hdiutil", "attach", "-nobrowse", "-mountpoint", str(mount), str(image)],
    ):
        made = subprocess.run(command, capture_output=True, text=True, check=False)
        if made.returncode != 0:
            pytest.skip(f"hdiutil cannot make a volume here: {made.stderr}")
    try:
        yield mount
    finally:
        subprocess.run(
            ["hdiutil", "detach", "-force", str(mount)],
            capture_output=True,
            check=False,
        )


@pytest.fixture
def other_volume(scratch_dir):
    """A small HFS+ volume mounted for the test, which shares no blocks with the volume the
    repositories are on and cannot clone files itself, but keeps permissions and links."""
    yield from _hdiutil_volume(scratch_dir, "other_volume", "HFS+", "50m")


@pytest.fixture
def apfs_volume(scratch_dir):
    """A small APFS volume mounted for the test, another volume than the one the repositories
    are on, of the one file system Lore verifies as local on macOS."""
    yield from _hdiutil_volume(scratch_dir, "apfs_volume", "APFS", "100m")
