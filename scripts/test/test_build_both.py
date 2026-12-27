# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests of `scripts/build-both.py`, and of `--lore-client-binary` and `--lore-server-binary`, which
name the binaries in the target directory the script builds into, wherever it is: `smoke` those it
builds, `debug` those of a plain `cargo build` and `release` those of `cargo build --release`."""

import functools
import json
import os
import shutil
import signal
import subprocess
import sys
import time
import tomllib
from pathlib import Path

import build_both_stand_in
import conftest
import pytest

EXE = ".exe" if sys.platform == "win32" else ""


@functools.cache
def _build_both():
    """`scripts/build-both.py` as a module, one for the test process."""
    return build_both_stand_in.build_both_module()


def _set_in_or_above_the_repository(key: str) -> bool:
    """Whether a cargo configuration file in the repository's root or a directory above it sets
    `build.<key>`, which takes precedence over the one in `CARGO_HOME`."""
    root = conftest.REPOSITORY_ROOT
    for directory in (root, *root.parents):
        for name in ("config.toml", "config"):
            config = directory / ".cargo" / name
            try:
                with config.open("rb") as file:
                    if key in tomllib.load(file).get("build", {}):
                        return True
            except (OSError, tomllib.TOMLDecodeError):
                pass
    return False


def _set_target_dir(monkeypatch, scratch_dir, setting: str) -> Path | None:
    """Names a target directory through `setting`, and returns the directory cargo then builds
    into, or None for `default`, which names none. `build.target-dir` sets it in a cargo
    configuration file, the one in `CARGO_HOME`."""
    if setting == "default":
        return None
    if setting == "relative CARGO_TARGET_DIR":
        monkeypatch.setenv("CARGO_TARGET_DIR", "smoke-target")
        return conftest.REPOSITORY_ROOT / "smoke-target"
    target = scratch_dir("smoke-target")
    if setting == "build.target-dir":
        if _set_in_or_above_the_repository("target-dir"):
            pytest.skip(
                "a cargo configuration file in or above the repository sets the target "
                "directory"
            )
        cargo_home = scratch_dir("cargo-home", create=True)
        (cargo_home / "config.toml").write_text(
            f"[build]\ntarget-dir = {json.dumps(str(target), ensure_ascii=False)}\n",
            encoding="utf-8",
        )
        monkeypatch.setenv("CARGO_HOME", str(cargo_home))
    else:
        monkeypatch.setenv(setting, str(target))
    return target


@pytest.fixture
def cargo_target_dir_cleared():
    """Clears the target directory conftest keeps for the process, before and after the test, so
    that the test reads it under its own environment and the tests after it under theirs."""
    conftest._cargo_target_dir.cache_clear()
    yield
    conftest._cargo_target_dir.cache_clear()


@pytest.mark.smoke
@pytest.mark.skipif(
    shutil.which("cargo") is None, reason="needs cargo, as build-both.py does"
)
@pytest.mark.parametrize(
    "setting",
    [
        "default",
        "CARGO_TARGET_DIR",
        "relative CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "build.target-dir",
    ],
)
def test_the_binary_options_name_the_binaries_where_cargo_builds_them(
    monkeypatch, scratch_dir, cargo_target_dir_cleared, setting
):
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    monkeypatch.delenv("CARGO_BUILD_TARGET_DIR", raising=False)
    target = _set_target_dir(monkeypatch, scratch_dir, setting)
    built_into = _build_both().target_dir()
    for name in ("lore", "loreserver"):
        assert Path(conftest._binary_path("smoke", name)) == (
            built_into / "smoke" / "debug" / f"{name}{EXE}"
        )
        for profile_dir in ("debug", "release"):
            assert Path(conftest._binary_path(profile_dir, name)) == (
                built_into / profile_dir / f"{name}{EXE}"
            )
    if target is not None:
        assert built_into == target


@pytest.mark.smoke
@pytest.mark.parametrize(
    "variable", [None, "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
)
def test_without_cargo_the_binary_options_take_the_target_directory_from_the_environment(
    monkeypatch, scratch_dir, cargo_target_dir_cleared, variable
):
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    monkeypatch.delenv("CARGO_BUILD_TARGET_DIR", raising=False)
    monkeypatch.setenv("PATH", str(scratch_dir("no-cargo", create=True)))
    target = conftest.REPOSITORY_ROOT / "target"
    if variable is not None:
        target = scratch_dir("smoke-target")
        monkeypatch.setenv(variable, str(target))
    assert Path(conftest._binary_path("smoke", "lore")) == (
        target / "smoke" / "debug" / f"lore{EXE}"
    )


class _Options:
    """Stands in for pytest's config, with `--lore-client-binary` set to `client`."""

    def __init__(self, client: str):
        self.client = client

    def getoption(self, name: str) -> str:
        assert name == "--lore-client-binary"
        return self.client


@pytest.mark.smoke
@pytest.mark.parametrize("named_by", ["option", "LORE_EXECUTABLE_PATH"])
def test_the_c_api_tests_load_the_library_beside_a_client_named_by_path(
    monkeypatch, scratch_dir, named_by
):
    from lore_ffi import library_filename

    build = scratch_dir("elsewhere-build", create=True)
    client = build / f"lore{EXE}"
    client.write_bytes(b"")
    monkeypatch.delenv("LORE_LIBRARY_PATH", raising=False)
    monkeypatch.delenv("LORE_EXECUTABLE_PATH", raising=False)
    if named_by == "option":
        options = _Options(str(client))
    else:
        monkeypatch.setenv("LORE_EXECUTABLE_PATH", str(client))
        options = _Options("debug")
    assert (
        Path(conftest._library_path(options)) == (build / library_filename()).resolve()
    )

    named = build / "named-library"
    monkeypatch.setenv("LORE_LIBRARY_PATH", str(named))
    assert Path(conftest._library_path(options)) == named.resolve()


@pytest.mark.smoke
def test_the_job_limit_reads_a_count_as_cargo_reads_its_jobs(monkeypatch):
    build_both = _build_both()
    monkeypatch.setattr(build_both, "available_processors", lambda: 8)
    monkeypatch.setattr(build_both, "configured_jobs", lambda: None)
    assert build_both.job_limit("4") == 4
    assert build_both.job_limit("-2") == 6
    assert build_both.job_limit("-20") == 1
    assert build_both.job_limit("default") == 8
    monkeypatch.setenv("CARGO_BUILD_JOBS", "3")
    assert build_both.job_limit(None) == 3
    monkeypatch.delenv("CARGO_BUILD_JOBS")
    assert build_both.job_limit(None) == 8
    for invalid in ("0", "many", str(build_both.MAX_JOBS + 1)):
        with pytest.raises(SystemExit):
            build_both.job_limit(invalid)
    assert build_both.job_limit(str(build_both.MAX_JOBS)) == build_both.MAX_JOBS
    monkeypatch.setattr(
        build_both, "available_processors", lambda: build_both.MAX_JOBS + 100
    )
    assert build_both.job_limit("default") == build_both.MAX_JOBS
    assert build_both.job_limit("-2") == build_both.MAX_JOBS


@pytest.mark.smoke
def test_the_job_limit_reads_build_jobs_in_the_cargo_configuration(
    monkeypatch, scratch_dir
):
    """Where neither `--jobs` nor `CARGO_BUILD_JOBS` sets the job limit, `build.jobs` does, as
    for a cargo build: one job, with which the builds run one after the other, or a number of
    processors to leave free, also from a file the configuration file includes. The configuration
    file is UTF-8, as cargo reads it, whatever the locale's encoding, and one that is not TOML ends
    the script."""
    if _set_in_or_above_the_repository("jobs"):
        pytest.skip(
            "a cargo configuration file in or above the repository sets the job limit"
        )
    build_both = _build_both()
    monkeypatch.setattr(build_both, "available_processors", lambda: 8)
    monkeypatch.delenv("CARGO_BUILD_JOBS", raising=False)
    cargo_home = scratch_dir("cargo-home", create=True)
    monkeypatch.setenv("CARGO_HOME", str(cargo_home))
    config = cargo_home / "config.toml"
    config.write_text(
        "# \u00e4\u00f6\u00fc \u0159\n[build]\njobs = 1\n", encoding="utf-8"
    )
    assert build_both.job_limit(None) == 1
    config.write_text("[build]\njobs = -2\n")
    assert build_both.job_limit(None) == 6
    (cargo_home / "jobs.toml").write_text("[build]\njobs = 2\n")
    config.write_text('include = ["jobs.toml"]\n')
    assert build_both.job_limit(None) == 2
    config.write_text("[build\njobs = 1\n")
    with pytest.raises(SystemExit):
        build_both.job_limit(None)
    monkeypatch.setenv("CARGO_BUILD_JOBS", "3")
    assert build_both.job_limit(None) == 3
    assert build_both.job_limit("4") == 4


@pytest.mark.smoke
def test_the_job_limit_reads_build_jobs_in_a_cargo_home_relative_to_the_repository(
    monkeypatch, scratch_dir
):
    """Cargo runs in the repository's root, so a relative `CARGO_HOME` is a path from there,
    wherever the script was started."""
    if _set_in_or_above_the_repository("jobs"):
        pytest.skip(
            "a cargo configuration file in or above the repository sets the job limit"
        )
    cargo_home = scratch_dir("cargo-home", create=True)
    if cargo_home.drive.lower() != conftest.REPOSITORY_ROOT.drive.lower():
        pytest.skip(
            "no relative path leads from the repository to a scratch directory on another "
            "drive"
        )
    build_both = _build_both()
    monkeypatch.setattr(build_both, "available_processors", lambda: 8)
    monkeypatch.delenv("CARGO_BUILD_JOBS", raising=False)
    (cargo_home / "config.toml").write_text("[build]\njobs = 1\n")
    relative = os.path.relpath(cargo_home, conftest.REPOSITORY_ROOT)
    monkeypatch.setenv("CARGO_HOME", relative)
    monkeypatch.chdir(scratch_dir("elsewhere", create=True))
    assert build_both.job_limit(None) == 1


@pytest.mark.smoke
def test_the_processors_available_follow_the_cpu_quotas_of_the_cgroup_and_those_above_it(
    monkeypatch, scratch_dir
):
    """The process's cgroup (version 2) is nested below the mount, as a systemd scope is, and the
    cgroup above it may or may not set a quota of its own."""
    build_both = _build_both()
    root = scratch_dir("cgroup", create=True)
    parent = root / "user.slice"
    group = parent / "build.scope"
    group.mkdir(parents=True)
    proc_cgroup = scratch_dir("proc-self-cgroup")
    proc_cgroup.write_text("0::/user.slice/build.scope\n")
    monkeypatch.setattr(build_both, "CGROUP_ROOT", root)
    monkeypatch.setattr(build_both, "PROC_CGROUP", proc_cgroup)
    monkeypatch.setattr(os, "process_cpu_count", lambda: 32)
    (parent / "cpu.max").write_text("max 100000\n")
    (group / "cpu.max").write_text("200000 100000\n")
    assert build_both.cpu_quota() == 2
    assert build_both.available_processors() == 2
    (parent / "cpu.max").write_text("100000 100000\n")
    assert build_both.cpu_quota() == 1
    (parent / "cpu.max").write_text("max 100000\n")
    (group / "cpu.max").write_text("max 100000\n")
    assert build_both.cpu_quota() is None
    assert build_both.available_processors() == 32
    (root / "cpu.max").write_text("400000 100000\n")
    proc_cgroup.write_text("0::/\n")
    assert build_both.cpu_quota() == 4


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32", reason="the job server is a pipe on Linux and macOS"
)
def test_the_job_server_holds_the_tokens_it_is_given_and_one_more_when_a_build_ends():
    build_both = _build_both()
    server = build_both.JobServer(5)
    read_end, write_end = server.fds
    os.set_blocking(read_end, False)
    try:
        assert _held(read_end) == b"+" * 5
        server.add_token()
        assert _held(read_end) == b"+"
    finally:
        os.close(read_end)
        os.close(write_end)
    # At the largest job limit, every token fits in the pipe before any is read.
    server = build_both.JobServer(build_both.MAX_JOBS - 2)
    server.add_token()
    read_end, write_end = server.fds
    os.set_blocking(read_end, False)
    try:
        assert _held(read_end) == b"+" * (build_both.MAX_JOBS - 1)
    finally:
        os.close(read_end)
        os.close(write_end)


def _held(reader: int) -> bytes:
    """What the pipe holds, read through `reader`, a read end that doesn't wait."""
    held = b""
    try:
        while chunk := os.read(reader, 65536):
            held += chunk
    except BlockingIOError:
        pass
    return held


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform != "win32", reason="the job server is a named semaphore on Windows"
)
def test_the_job_server_semaphore_holds_the_tokens_it_is_given_and_one_more_when_a_build_ends():
    import ctypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenSemaphoreW.restype = ctypes.c_void_p
    kernel32.OpenSemaphoreW.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_wchar_p]
    kernel32.WaitForSingleObject.restype = ctypes.c_uint32
    kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    synchronize, wait_object_0 = 0x00100000, 0x00000000
    server = _build_both().JobServer(5)
    handle = kernel32.OpenSemaphoreW(synchronize, False, server.auth)
    try:
        assert handle

        def taken() -> int:
            count = 0
            while kernel32.WaitForSingleObject(handle, 0) == wait_object_0:
                count += 1
            return count

        assert taken() == 5
        server.add_token()
        assert taken() == 1
    finally:
        if handle:
            kernel32.CloseHandle(handle)
        kernel32.CloseHandle(server._sem)


class _Ended:
    """A process that has ended with `returncode`, as `build-both.py` waits for one."""

    def __init__(self, returncode: int):
        self.returncode = returncode
        self.args = ["ended"]

    def poll(self) -> int:
        return self.returncode


@pytest.mark.smoke
def test_a_process_a_console_event_ended_stops_the_script(monkeypatch):
    """On Windows the script can see a process it started end of the console's Ctrl+Break before
    its own handler has run, since the console sends the event to each process on a thread of its
    own."""
    build_both = _build_both()
    monkeypatch.setattr(build_both, "STOPPED_BY", None)
    assert build_both.wait(_Ended(1)) == 1
    with pytest.raises(build_both.Stopped) as stopped:
        build_both.wait(_Ended(build_both.STATUS_CONTROL_C_EXIT))
    assert stopped.value.args[0] == signal.SIGINT


STAND_IN = conftest.REPOSITORY_ROOT / "scripts" / "test" / "build_both_stand_in.py"
# How long a test gives the script to reach the step where the test sends the signal, and then to
# exit: no build runs, so the bounds leave room for a slow, loaded runner.
STARTS_WITHIN_SECONDS = 60
EXITS_WITHIN_SECONDS = 60
# The script's wait for the processes it started, where the test needs them to end by the signal
# alone, and where it needs the script to kill them.
LONGER_THAN_THE_TEST = 3600
SHORT = 1
NO_SIGTERM_ON_WINDOWS = (
    "Windows delivers no SIGTERM: Popen.send_signal(SIGTERM) there ends the process with "
    "TerminateProcess, which it cannot handle"
)
NO_SIGINT_TO_A_GROUP_ON_WINDOWS = (
    "Windows delivers no Ctrl+C to a process group of its own: such a group starts with Ctrl+C "
    "disabled"
)
# The steps after each one, which must not start once a signal has stopped the script.
LATER_STEPS = {
    "metadata": ["smoke-build", "test-build", "unit-suite", "smoke-suite"],
    "smoke-build": ["unit-suite", "smoke-suite"],
    "test-build": ["unit-suite", "smoke-suite"],
    "output-held": ["unit-suite", "smoke-suite"],
    "unit-suite": ["smoke-suite"],
}


# How long a step the script stopped may take to end once the script has exited. On Windows a
# step started through the venv's `python.exe`, a launcher, is the launcher's child, which ends a
# moment after the launcher does.
STEP_ENDS_WITHIN_SECONDS = 5


def _ends_within(pid: int, seconds: float) -> bool:
    """Whether the process `pid` has ended or ends within `seconds`."""
    deadline = time.monotonic() + seconds
    while _running(pid):
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.05)
    return True


def _running(pid: int) -> bool:
    """Whether the process `pid` still runs."""
    if sys.platform == "win32":
        import ctypes

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.OpenProcess.restype = ctypes.c_void_p
        kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        synchronize, wait_timeout = 0x00100000, 0x00000102
        handle = kernel32.OpenProcess(synchronize, False, pid)
        if not handle:
            return False
        try:
            return kernel32.WaitForSingleObject(handle, 0) == wait_timeout
        finally:
            kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def _start_build_both(
    directory: Path,
    *,
    blocks: str,
    on_signal: str,
    grace: float,
    jobs: str,
    output_wait: float = LONGER_THAN_THE_TEST,
    sigint: str = "default",
    fails: str = "",
    interrupted_start: str = "",
    interrupted_alone: str = "",
    output=subprocess.DEVNULL,
) -> subprocess.Popen:
    """Starts `build-both.py --jobs <jobs> --unit --smoke` against the stand-ins of
    `build_both_stand_in.py`, in a process group of its own, as a terminal runs a command."""
    if sys.platform == "win32":
        group = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    else:
        group = {"start_new_session": True}
    return subprocess.Popen(
        [sys.executable, str(STAND_IN), str(directory), blocks, on_signal, str(grace)]
        + [str(output_wait), sigint, fails, interrupted_start, interrupted_alone]
        + ["--jobs", jobs, "--unit", "--smoke"],
        stdout=output,
        stderr=subprocess.STDOUT,
        **group,
    )


def _wait_for_step(script: subprocess.Popen, started: Path) -> None:
    deadline = time.monotonic() + STARTS_WITHIN_SECONDS
    while not started.exists():
        assert script.poll() is None, "the script ended before the step started"
        assert time.monotonic() < deadline, "the step did not start"
        time.sleep(0.05)


def _send(script: subprocess.Popen, *, interrupt: bool) -> None:
    """Sends the script SIGTERM, or Ctrl+C as a terminal does, to its whole process group. Windows
    can't send Ctrl+C to one process group, and a process group of its own starts with Ctrl+C
    disabled, so there Ctrl+Break, which the script takes for Ctrl+C, stands in."""
    if not interrupt:
        script.send_signal(signal.SIGTERM)
    elif sys.platform == "win32":
        script.send_signal(signal.CTRL_BREAK_EVENT)
    else:
        os.killpg(script.pid, signal.SIGINT)


def _end(script: subprocess.Popen) -> None:
    """Ends the script and, on Linux and macOS, every process in its process group."""
    if script.poll() is None:
        if sys.platform == "win32":
            script.kill()
        else:
            os.killpg(script.pid, signal.SIGKILL)
        script.wait()


def _stop_build_both(
    scratch_dir,
    *,
    interrupt: bool,
    blocks: str,
    on_signal: str,
    grace: float,
    jobs: str,
    output_read: bool = True,
) -> None:
    """Runs the script, sends it Ctrl+C (`interrupt`) or SIGTERM once each step `blocks` names, a
    list `<step>,...`, waits to be ended, and checks that the script exits as a shell reports a
    process that signal ended, within the bound; that the steps have gone; and that no step after
    the last of them started. With `output_read` false, the script's output loses its reader
    before the signal."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks=blocks,
        on_signal=on_signal,
        grace=grace,
        jobs=jobs,
        output=subprocess.DEVNULL if output_read else subprocess.PIPE,
    )
    steps = blocks.split(",")
    blocked = [directory / f"{step}-started" for step in steps]
    later = LATER_STEPS[steps[-1]]
    if blocks == "smoke-build" and jobs == "1":
        later = ["test-build", *later]
    try:
        for started in blocked:
            _wait_for_step(script, started)
        if not output_read:
            script.stdout.close()
        _send(script, interrupt=interrupt)
        expected = 130 if interrupt else 128 + signal.SIGTERM
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == expected
        for started in blocked:
            assert _ends_within(int(started.read_text()), STEP_ENDS_WITHIN_SECONDS)
        for step in later:
            assert not (directory / f"{step}-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize("jobs", ["1", "4"])
@pytest.mark.parametrize("blocks", ["metadata", "smoke-build", "unit-suite"])
def test_ctrl_c_stops_the_script_before_the_next_step(scratch_dir, blocks, jobs):
    """The interrupt reaches each running step, from the terminal on Linux and macOS and from the
    script on Windows; the script waits for the steps to end, starts nothing more and exits. Where
    the interrupt comes during the builds and they run at once, it comes while both run."""
    if blocks == "smoke-build" and jobs != "1":
        blocks = "smoke-build,test-build"
    _stop_build_both(
        scratch_dir,
        interrupt=True,
        blocks=blocks,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs=jobs,
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "step, jobs",
    [("metadata", "1"), ("smoke-build", "1"), ("test-build", "4"), ("unit-suite", "4")],
)
def test_ctrl_c_that_comes_as_the_script_starts_a_step_ends_that_step(
    scratch_dir, step, jobs
):
    """The interrupt comes after the script has looked for one and before the step's process
    exists, so it can't reach the step. The script kills the step at once, starts nothing more and
    exits."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks=step,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs=jobs,
        interrupted_start=step,
    )
    later = LATER_STEPS[step]
    if step == "smoke-build":
        later = ["test-build", *later]
    try:
        _wait_for_step(script, directory / f"{step}-starting")
        _send(script, interrupt=True)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 130
        assert _ends_within(
            int((directory / f"{step}-process").read_text()), STEP_ENDS_WITHIN_SECONDS
        )
        for later_step in later:
            assert not (directory / f"{later_step}-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_SIGTERM_ON_WINDOWS)
@pytest.mark.parametrize(
    "step, jobs",
    [("metadata", "1"), ("smoke-build", "1"), ("test-build", "4"), ("unit-suite", "4")],
)
def test_sigterm_that_comes_as_the_script_starts_a_step_reaches_that_step(
    scratch_dir, step, jobs
):
    """SIGTERM reaches the script alone, after it has looked for a stop and before the step's
    process exists. The script sends it on to the step it started, which runs its cleanup before it
    ends, starts nothing more and exits."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks=step,
        on_signal="cleans-up",
        grace=LONGER_THAN_THE_TEST,
        jobs=jobs,
        interrupted_start=step,
    )
    later = LATER_STEPS[step]
    if step == "smoke-build":
        later = ["test-build", *later]
    try:
        _wait_for_step(script, directory / f"{step}-starting")
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        assert (directory / f"{step}-cleaned-up").exists()
        for later_step in later:
            assert not (directory / f"{later_step}-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform != "win32",
    reason="on Linux and macOS the terminal's SIGINT reaches every process of the group, and "
    "the script passes none on",
)
@pytest.mark.parametrize(
    "blocks, jobs",
    [("metadata", "1"), ("smoke-build,test-build", "4"), ("unit-suite", "4")],
)
def test_ctrl_c_that_reaches_the_script_alone_stops_the_steps(
    scratch_dir, blocks, jobs
):
    """The interrupt reaches the script alone, as a Ctrl+C that the console delivered to no step.
    The script passes it on to each step as Ctrl+Break, waits for the steps to end, starts nothing
    more and exits."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks=blocks,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs=jobs,
        interrupted_alone=blocks,
    )
    steps = blocks.split(",")
    try:
        assert script.wait(timeout=STARTS_WITHIN_SECONDS + EXITS_WITHIN_SECONDS) == 130
        for step in steps:
            assert _ends_within(
                int((directory / f"{step}-started").read_text()),
                STEP_ENDS_WITHIN_SECONDS,
            )
        for step in LATER_STEPS[steps[-1]]:
            assert not (directory / f"{step}-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_SIGTERM_ON_WINDOWS)
@pytest.mark.parametrize("jobs", ["1", "4"])
@pytest.mark.parametrize("blocks", ["metadata", "smoke-build", "unit-suite"])
def test_a_terminated_script_terminates_the_step_and_exits(scratch_dir, blocks, jobs):
    """SIGTERM reaches the script alone, which terminates the step, starts nothing more and
    exits."""
    _stop_build_both(
        scratch_dir,
        interrupt=False,
        blocks=blocks,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs=jobs,
    )


@pytest.mark.smoke
@pytest.mark.parametrize("output_read", [True, False], ids=["output", "no-reader"])
@pytest.mark.parametrize(
    "interrupt",
    [
        True,
        pytest.param(
            False,
            marks=pytest.mark.skipif(
                sys.platform == "win32", reason=NO_SIGTERM_ON_WINDOWS
            ),
        ),
    ],
    ids=["ctrl-c", "sigterm"],
)
def test_the_script_kills_a_step_that_outlasts_its_wait_and_exits(
    scratch_dir, interrupt, output_read
):
    """Also where the script's output has lost its reader, as when Ctrl+C has ended the `tee` it
    is piped to."""
    _stop_build_both(
        scratch_dir,
        interrupt=interrupt,
        blocks="unit-suite",
        on_signal="ignores",
        grace=SHORT,
        jobs="4",
        output_read=output_read,
    )


# A memory page, the unit a Linux pipe holds its bytes in.
PAGE = os.sysconf("SC_PAGESIZE") if hasattr(os, "sysconf") else 4096


def _unread_pipe(directory: Path) -> tuple[int, int, int]:
    """Makes a FIFO in `directory`, a pipe that stands in for the output of a program that has
    stopped reading, and opens it: a read end that nothing reads, a write end for the script, and
    a write end that doesn't wait, to fill the pipe with."""
    fifo = directory / "output"
    os.mkfifo(fifo)
    reader = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
    return (
        reader,
        os.open(fifo, os.O_WRONLY),
        os.open(fifo, os.O_WRONLY | os.O_NONBLOCK),
    )


def _fill(filler: int) -> None:
    """Writes to the pipe through `filler`, a write end that doesn't wait, until the pipe holds
    all it can, in whole pages."""
    for size in (PAGE, 1):
        try:
            while True:
                os.write(filler, b"x" * size)
        except BlockingIOError:
            pass


def _leave_room(reader: int, filler: int, room: int) -> None:
    """Fills the pipe, reads a page from it and writes that page back short of `room` bytes, so
    that the pipe takes `room` bytes more and no more: a Linux pipe fills the end of its last page
    before it takes another."""
    _fill(filler)
    os.read(reader, PAGE)
    os.write(filler, b"x" * (PAGE - room))


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_SIGTERM_ON_WINDOWS)
@pytest.mark.parametrize("blocks", ["smoke-build", "unit-suite"])
def test_a_terminated_script_exits_while_its_output_is_full_and_unread(
    scratch_dir, blocks
):
    """The script's output is a pipe whose reader stays open and reads nothing, as when the
    program it is piped to has stopped reading, and the pipe is full when SIGTERM comes."""
    directory = scratch_dir("build-both-stand-in", create=True)
    reader, writer, filler = _unread_pipe(directory)
    script = None
    try:
        script = _start_build_both(
            directory,
            blocks=blocks,
            on_signal="ends",
            grace=LONGER_THAN_THE_TEST,
            jobs="4",
            output=writer,
        )
        blocked = directory / f"{blocks}-started"
        _wait_for_step(script, blocked)
        _fill(filler)
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        assert _ends_within(int(blocked.read_text()), STEP_ENDS_WITHIN_SECONDS)
    finally:
        if script is not None:
            _end(script)
        for fd in (reader, writer, filler):
            os.close(fd)


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform != "linux",
    reason="the room left in the pipe is exact only where a FIFO is a pipe that fills page by "
    "page, as on Linux: on macOS it is a pair of sockets, and Windows delivers no SIGTERM",
)
def test_a_terminated_script_exits_while_a_build_s_line_waits_for_its_output(
    scratch_dir,
):
    """The script's output is a pipe whose reader stays open and reads nothing, with room for the
    line that names the smoke build, but not for the one that names the unit tests' build, which
    the script writes once the smoke build has started. The unit tests' build doesn't start."""
    build_both = _build_both()
    directory = scratch_dir("build-both-stand-in", create=True)
    stand_in = [sys.executable, str(STAND_IN), "cargo", str(directory)]
    cargo = stand_in + ["smoke-build", "ends", ""]
    smoke_dir = (directory / "target" / "smoke").resolve()
    smoke_build = cargo + build_both.SMOKE_BUILD + ["--target-dir", str(smoke_dir)]
    smoke_line = f"[smoke] {' '.join(smoke_build)}\n".encode()
    test_line = f"[tests] {' '.join(cargo + build_both.TEST_BUILD)}\n".encode()
    reader, writer, filler = _unread_pipe(directory)
    script = None
    try:
        _leave_room(reader, filler, len(smoke_line) + len(test_line) // 2)
        script = _start_build_both(
            directory,
            blocks="smoke-build",
            on_signal="ends",
            grace=LONGER_THAN_THE_TEST,
            jobs="4",
            output=writer,
        )
        blocked = directory / "smoke-build-started"
        _wait_for_step(script, blocked)
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        assert _ends_within(int(blocked.read_text()), STEP_ENDS_WITHIN_SECONDS)
        assert not (directory / "test-build-started").exists()
    finally:
        if script is not None:
            _end(script)
        for fd in (reader, writer, filler):
            os.close(fd)


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_SIGTERM_ON_WINDOWS)
def test_a_terminated_script_exits_while_a_process_a_build_started_holds_its_output(
    scratch_dir,
):
    """The script stops waiting for the builds' output, which a process the smoke build started
    holds open after the build has ended. The process is not one the script started, so it stays,
    and the test ends it."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="output-held",
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs="4",
    )
    holding = directory / "output-held-started"
    try:
        _wait_for_step(script, holding)
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        for step in LATER_STEPS["output-held"]:
            assert not (directory / f"{step}-started").exists()
    finally:
        _end(script)
        _end_holder(holding)


def _end_holder(holding: Path) -> None:
    """Ends the process that holds a build's output, once it has written its process ID to
    `holding`, which it does a second after the build has ended."""
    deadline = time.monotonic() + STARTS_WITHIN_SECONDS
    while not holding.exists() and time.monotonic() < deadline:
        time.sleep(0.05)
    if holding.exists():
        try:
            os.kill(int(holding.read_text()), signal.SIGKILL)
        except ProcessLookupError:
            pass


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="the stand-in's process that holds the output waits for the build to end by its "
    "parent's process ID, which Windows keeps after the parent has ended",
)
def test_the_script_goes_on_after_its_wait_for_output_a_process_a_build_started_holds(
    scratch_dir,
):
    """A process the smoke build started holds the build's output open after the build has
    ended. The script waits for that output no longer than `OUTPUT_WAIT_SECONDS`, then goes on to
    the unit and smoke suites, and each build's own last line comes before the line that gives
    the build's exit status."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="output-held",
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        output_wait=SHORT,
        jobs="4",
        output=subprocess.PIPE,
    )
    try:
        output, _ = script.communicate(timeout=EXITS_WITHIN_SECONDS)
        assert script.returncode == 0
        assert (directory / "smoke-suite-started").exists()
        lines = output.decode().splitlines()
        for name, build in (("smoke", "smoke-build"), ("tests", "test-build")):
            exit_line = next(
                i for i, line in enumerate(lines) if line.startswith(f"[{name}] exit ")
            )
            assert lines.index(f"[{name}] {build} ends") < exit_line
    finally:
        _end(script)
        _end_holder(directory / "output-held-started")


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_SIGINT_TO_A_GROUP_ON_WINDOWS)
def test_a_script_started_with_sigint_ignored_goes_on_after_ctrl_c(scratch_dir):
    """Ctrl+C ends the unit suite's step, whose SIGINT the stand-in does not ignore, but not the
    script, which goes on to the smoke suite and exits with the unit suite's status."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="unit-suite",
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs="4",
        sigint="ignored",
    )
    try:
        _wait_for_step(script, directory / "unit-suite-started")
        _send(script, interrupt=True)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGINT
        assert (directory / "smoke-suite-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize("jobs", ["1", "4"])
@pytest.mark.parametrize(
    "fails, exit_status",
    [
        ("", 0),
        ("smoke-build=3,test-build=5", 3),
        ("test-build=5", 5),
        ("unit-suite=4,smoke-suite=6", 4),
        ("smoke-suite=6", 6),
    ],
)
def test_the_script_exits_with_the_status_of_the_first_step_that_failed(
    scratch_dir, fails, exit_status, jobs
):
    """The steps in order: the smoke build, the unit tests' build, the unit suite and the smoke
    suite."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="none",
        on_signal="ends",
        grace=SHORT,
        jobs=jobs,
        fails=fails,
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == exit_status
    finally:
        _end(script)


def _group_ended(group: int) -> bool:
    """Whether every process of the process group `group` has ended."""
    try:
        os.killpg(group, 0)
    except ProcessLookupError:
        return True
    return False


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="the test looks for the processes left in the script's process group with "
    "os.killpg, which Windows lacks",
)
@pytest.mark.parametrize("on_signal", ["ends", "ignores"])
def test_a_build_the_script_cannot_start_ends_the_build_it_started(
    scratch_dir, on_signal
):
    """Where the script cannot start the unit tests' build, as when the system can start no more
    processes, and no more threads for its messages, it ends the smoke build it started, by a
    kill where the build ignores SIGTERM, before it fails with that error."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="smoke-build",
        on_signal=on_signal,
        grace=SHORT,
        jobs="4",
        fails="test-build=unstartable",
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 1
        assert _group_ended(script.pid)
    finally:
        _end(script)
        if not _group_ended(script.pid):
            os.killpg(script.pid, signal.SIGKILL)


@pytest.mark.smoke
def test_the_smoke_suite_runs_without_the_variables_that_name_other_binaries(
    scratch_dir, monkeypatch
):
    """`LORE_EXECUTABLE_PATH` and `LORE_SERVER_EXECUTABLE_PATH` name the binaries the smoke suite
    runs ahead of the options that name the smoke binaries."""
    for name in _build_both().BINARY_VARIABLES:
        monkeypatch.setenv(name, "elsewhere")
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory, blocks="none", on_signal="ends", grace=SHORT, jobs="4"
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        assert json.loads((directory / "smoke-suite-environment").read_text()) == {}
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize("jobs", ["1", "4"])
def test_the_builds_run_without_a_job_server_the_script_inherits(
    scratch_dir, monkeypatch, jobs
):
    """Cargo joins a job server that `CARGO_MAKEFLAGS`, `MAKEFLAGS` or `MFLAGS` names, as `make`
    hands one on, in place of keeping to its own job limit: with one job the builds get none of
    them, and at once only the script's own `CARGO_MAKEFLAGS`."""
    inherited = "-j8 --jobserver-auth=fifo:elsewhere"
    for name in _build_both().JOBSERVER_VARIABLES:
        monkeypatch.setenv(name, inherited)
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory, blocks="none", on_signal="ends", grace=SHORT, jobs=jobs
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        for build in ("smoke-build", "test-build"):
            given = json.loads((directory / f"{build}-environment").read_text())
            assert set(given) == (set() if jobs == "1" else {"CARGO_MAKEFLAGS"})
            assert inherited not in given.values()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize("jobs", ["1", "4"])
def test_the_builds_and_the_unit_suite_compile_through_the_compiler_wrapper(
    scratch_dir, jobs
):
    """Both builds and the unit suite name the wrapper as both compiler wrappers, with the
    repository's root: compiled into the smoke build's own target directory for the smoke build,
    where `cargo.py` with that `--target-dir` compiles it, so either command reuses the other's
    build, and into the target directory for the unit tests' build and the unit suite."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory, blocks="none", on_signal="ends", grace=SHORT, jobs=jobs
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        for step in ("smoke-build", "test-build", "unit-suite"):
            given = json.loads(
                (directory / f"{step}-crate-flags-environment").read_text()
            )
            wrapper = Path(given["RUSTC_WRAPPER"])
            assert given["RUSTC_WORKSPACE_WRAPPER"] == str(wrapper)
            assert wrapper.is_file()
            wrappers = (
                directory / "target" / "smoke"
                if step == "smoke-build"
                else directory / "target"
            ) / "lore-crate-flags"
            assert wrapper.is_relative_to(wrappers)
            assert given["LORE_CRATE_FLAGS_ROOT"] == str(conftest.REPOSITORY_ROOT)
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="the failing compiler is /bin/false, which Windows lacks",
)
def test_a_wrapper_that_fails_to_compile_ends_the_script_before_the_builds(
    scratch_dir, monkeypatch
):
    monkeypatch.setenv("RUSTC", "/bin/false")
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory, blocks="none", on_signal="ends", grace=SHORT, jobs="4"
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 1
        assert not (directory / "smoke-build-started").exists()
        assert not (directory / "test-build-started").exists()
    finally:
        _end(script)


# A compiler that writes its process ID to the file `started` names, whole before the file
# appears, and then waits to be ended.
BLOCKING_COMPILER = """#!{python}
import os
import time
from pathlib import Path
started = Path({started!r})
partial = started.with_name(started.name + ".partial")
partial.write_text(str(os.getpid()))
os.replace(partial, started)
time.sleep(600)
"""


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_SIGTERM_ON_WINDOWS)
def test_sigterm_while_the_wrapper_compiles_ends_the_compiler_before_the_builds(
    scratch_dir, monkeypatch
):
    """No wrapper is compiled yet, and SIGTERM comes while the compiler runs. The script ends the
    compiler, starts neither build and exits."""
    directory = scratch_dir("build-both-stand-in", create=True)
    started = directory / "compiler-started"
    compiler = directory / "rustc"
    compiler.write_text(
        BLOCKING_COMPILER.format(python=sys.executable, started=str(started))
    )
    compiler.chmod(0o755)
    monkeypatch.setenv("RUSTC", str(compiler))
    script = _start_build_both(
        directory,
        blocks="none",
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
        jobs="4",
    )
    try:
        _wait_for_step(script, started)
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        assert not _running(int(started.read_text()))
        assert not (directory / "smoke-build-started").exists()
        assert not (directory / "test-build-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "pytest_args, runs_the_directory",
    [
        ([], True),
        (["-n", "8", "-k", "clone"], True),
        (["-m", "smoke", "lore"], True),
        (["scripts/test/test_build_both.py"], False),
        (
            [
                "scripts/test/test_build_both.py::test_the_job_limit_reads_a_count_as_cargo_reads_its_jobs"
            ],
            False,
        ),
        (["-n", "4", "scripts/test/link"], False),
    ],
)
def test_the_smoke_suite_runs_the_tests_its_options_name_else_the_whole_directory(
    pytest_args, runs_the_directory
):
    command = _build_both().smoke_suite(pytest_args)
    assert command[len(command) - len(pytest_args) :] == pytest_args
    assert ("scripts/test/" in command) == runs_the_directory
    assert "--lore-client-binary=smoke" in command
    assert "--lore-server-binary=smoke" in command
