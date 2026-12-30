# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests of `scripts/build-both.py`, and of `--lore-client-binary` and `--lore-server-binary`, which
name the binaries in the target directory the script builds into, wherever it is: `debug` those it
and a plain `cargo build` build, and `release` those of `cargo build --release`."""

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
    assert (
        Path(conftest._binary_path("debug", "lore")) == target / "debug" / f"lore{EXE}"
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
    "metadata": ["test-build", "binary-build", "unit-suite", "smoke-suite"],
    "test-build": ["binary-build", "unit-suite", "smoke-suite"],
    "binary-build": ["unit-suite", "smoke-suite"],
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
    sigint: str = "default",
    fails: str = "",
    interrupted_start: str = "",
    interrupted_alone: str = "",
    options: tuple[str, ...] = (),
    output=subprocess.DEVNULL,
) -> subprocess.Popen:
    """Starts `build-both.py <options> --unit --smoke` against the stand-ins of
    `build_both_stand_in.py`, in a process group of its own, as a terminal runs a command."""
    if sys.platform == "win32":
        group = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    else:
        group = {"start_new_session": True}
    return subprocess.Popen(
        [sys.executable, str(STAND_IN), str(directory), blocks, on_signal, str(grace)]
        + [sigint, fails, interrupted_start, interrupted_alone]
        + [*options, "--unit", "--smoke"],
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
        output=subprocess.DEVNULL if output_read else subprocess.PIPE,
    )
    steps = blocks.split(",")
    blocked = [directory / f"{step}-started" for step in steps]
    later = LATER_STEPS[steps[-1]]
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
@pytest.mark.parametrize("blocks", list(LATER_STEPS))
def test_ctrl_c_stops_the_script_before_the_next_step(scratch_dir, blocks):
    """The interrupt reaches the running step, from the terminal on Linux and macOS and from the
    script on Windows; the script waits for the step to end, starts nothing more and exits."""
    _stop_build_both(
        scratch_dir,
        interrupt=True,
        blocks=blocks,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
    )


@pytest.mark.smoke
@pytest.mark.parametrize("step", list(LATER_STEPS))
def test_ctrl_c_that_comes_as_the_script_starts_a_step_ends_that_step(
    scratch_dir, step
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
        interrupted_start=step,
    )
    later = LATER_STEPS[step]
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
@pytest.mark.parametrize("step", list(LATER_STEPS))
def test_sigterm_that_comes_as_the_script_starts_a_step_reaches_that_step(
    scratch_dir, step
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
        interrupted_start=step,
    )
    later = LATER_STEPS[step]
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
@pytest.mark.parametrize("blocks", list(LATER_STEPS))
def test_ctrl_c_that_reaches_the_script_alone_stops_the_step(scratch_dir, blocks):
    """The interrupt reaches the script alone, as a Ctrl+C that the console delivered to no step.
    The script passes it on to the step as Ctrl+Break, waits for the step to end, starts nothing
    more and exits."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks=blocks,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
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
@pytest.mark.parametrize("blocks", list(LATER_STEPS))
def test_a_terminated_script_terminates_the_step_and_exits(scratch_dir, blocks):
    """SIGTERM reaches the script alone, which terminates the step, starts nothing more and
    exits."""
    _stop_build_both(
        scratch_dir,
        interrupt=False,
        blocks=blocks,
        on_signal="ends",
        grace=LONGER_THAN_THE_TEST,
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
@pytest.mark.parametrize("blocks", ["test-build", "unit-suite"])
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
    line that names the unit tests' build, but not for the one that names the binaries' build,
    which the script writes once the unit tests' build has ended. The binaries' build doesn't
    start."""
    build_both = _build_both()
    directory = scratch_dir("build-both-stand-in", create=True)
    cargo = [sys.executable, str(STAND_IN), "cargo", str(directory), "", "ends", ""]
    test_line = f"[tests] {' '.join(cargo + build_both.TEST_BUILD)}\n".encode()
    binary_line = f"[binaries] {' '.join(cargo + build_both.BINARY_BUILD)}\n".encode()
    reader, writer, filler = _unread_pipe(directory)
    script = None
    try:
        _leave_room(reader, filler, len(test_line) + len(binary_line) // 2)
        script = _start_build_both(
            directory,
            blocks="",
            on_signal="ends",
            grace=LONGER_THAN_THE_TEST,
            output=writer,
        )
        _wait_for_log(script, directory, "test-build ended")
        # Once the unit tests' build has ended, the script is held on the binaries' line.
        test_build = int((directory / "test-build-started").read_text())
        assert _ends_within(test_build, STEP_ENDS_WITHIN_SECONDS)
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        assert not (directory / "binary-build-started").exists()
    finally:
        if script is not None:
            _end(script)
        for fd in (reader, writer, filler):
            os.close(fd)


def _steps(directory: Path) -> list[str]:
    """The lines the stand-in's steps appended to `<directory>/steps`, in order."""
    try:
        return (directory / "steps").read_text().splitlines()
    except FileNotFoundError:
        return []


def _wait_for_log(script: subprocess.Popen, directory: Path, line: str) -> None:
    """Waits until a step of the stand-in has appended `line` to `<directory>/steps`."""
    deadline = time.monotonic() + STARTS_WITHIN_SECONDS
    while line not in _steps(directory):
        assert script.poll() is None, f"the script ended before {line!r}"
        assert time.monotonic() < deadline, f"no {line!r}"
        time.sleep(0.05)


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
@pytest.mark.parametrize(
    "fails, exit_status",
    [
        ("", 0),
        ("test-build=5,binary-build=3", 5),
        ("binary-build=3", 3),
        ("unit-suite=4,smoke-suite=6", 4),
        ("smoke-suite=6", 6),
    ],
)
def test_the_script_exits_with_the_status_of_the_first_step_that_failed(
    scratch_dir, fails, exit_status
):
    """The steps in order: the unit tests' build, the binaries' build, the unit suite and the
    smoke suite."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory, blocks="", on_signal="ends", grace=SHORT, fails=fails
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == exit_status
    finally:
        _end(script)


@pytest.mark.smoke
def test_the_binaries_build_after_the_unit_tests_in_the_same_target_directory_and_environment(
    scratch_dir,
):
    """The binaries' build starts once the unit tests' build has ended, then the unit suite and the
    smoke suite run. Neither build names a target directory of its own, and both get the same
    compiler wrapper and target directory variables, so cargo shares the unit tests' build with
    the binaries' build."""
    build_both = _build_both()
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        assert _steps(directory) == [
            f"{step} {event}"
            for step in (
                "metadata",
                "test-build",
                "binary-build",
                "unit-suite",
                "smoke-suite",
            )
            for event in ("started", "ended")
        ]
        builds = ("test-build", "binary-build")
        arguments = [
            json.loads((directory / f"{build}-arguments").read_text())
            for build in builds
        ]
        assert arguments == [build_both.TEST_BUILD, build_both.BINARY_BUILD]
        test_environment, binary_environment = (
            json.loads((directory / f"{build}-environment").read_text())
            for build in builds
        )
        assert "RUSTC_WRAPPER" in test_environment
        assert binary_environment == test_environment
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize("option", ["--jobs", "-j"])
def test_the_job_option_reaches_both_builds(scratch_dir, option):
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="",
        on_signal="ends",
        grace=SHORT,
        options=(option, "3"),
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        for build in ("test-build", "binary-build"):
            arguments = json.loads((directory / f"{build}-arguments").read_text())
            assert arguments[-2:] == ["-j", "3"]
            assert arguments.count("-j") == 1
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
def test_a_build_the_script_cannot_start_ends_the_script(scratch_dir):
    """Where the script cannot start the binaries' build, as when the system can start no more
    processes, and no more threads for its messages, it fails with that error, leaves no process
    behind and starts no later step."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(
        directory,
        blocks="",
        on_signal="ends",
        grace=SHORT,
        fails="binary-build=unstartable",
    )
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 1
        assert _group_ended(script.pid)
        for step in LATER_STEPS["test-build"]:
            assert not (directory / f"{step}-started").exists()
    finally:
        _end(script)
        if not _group_ended(script.pid):
            os.killpg(script.pid, signal.SIGKILL)


@pytest.mark.smoke
def test_the_smoke_suite_runs_without_the_variables_that_name_other_binaries(
    scratch_dir, monkeypatch
):
    """`LORE_EXECUTABLE_PATH` and `LORE_SERVER_EXECUTABLE_PATH` name the binaries the smoke suite
    runs ahead of its binary options, which name those the binaries' build wrote, and
    `LORE_LIBRARY_PATH` the `liblore` its tests use ahead of the one beside the client."""
    for name in build_both_stand_in.SMOKE_VARIABLES:
        monkeypatch.setenv(name, "elsewhere")
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        assert json.loads((directory / "smoke-suite-environment").read_text()) == {
            build_both_stand_in.EXPECTS_TEST_UTIL: "1"
        }
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "left",
    [build_both_stand_in.BUILT_WITHOUT_TEST_UTIL, b""],
    ids=["built-without", "empty"],
)
def test_an_artifact_a_build_without_test_util_left_is_built_again_before_the_smoke_suite(
    scratch_dir, left
):
    """A `liblore` that a build without `test-util` left in `deps`, or an empty one a link cut
    short left, which a binaries' build that takes it as fresh would keep, is removed before that
    build, which writes it again, and the smoke suite runs on the one built with `test-util`. One
    built with `test-util` stays."""
    build_both = _build_both()
    directory = scratch_dir("build-both-stand-in", create=True)
    deps = directory / "target" / "debug" / "deps"
    deps.mkdir(parents=True)
    (deps / build_both.LIBRARY).write_bytes(left)
    kept = deps / f"loreserver{build_both.EXE}"
    built_with = (
        build_both_stand_in.STAMP_MARKER
        + b"\0"
        + build_both_stand_in.TEST_UTIL_BUILD_MARK
        + b"kept"
    )
    kept.write_bytes(built_with)
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        assert "smoke-suite started" in _steps(directory)
        assert build_both.ARTIFACT_VARIANT.built_with_test_util(
            directory / "target" / "debug" / build_both.LIBRARY
        )
        assert kept.read_bytes() == built_with
    finally:
        _end(script)


@pytest.mark.smoke
def test_an_artifact_built_without_test_util_fails_the_script_before_the_suites(
    scratch_dir,
):
    """A binary the binaries' build writes without `test-util` ends the script with exit status 1,
    before the unit and smoke suites."""
    build_both = _build_both()
    directory = scratch_dir("build-both-stand-in", create=True)
    (directory / build_both_stand_in.WITHOUT_TEST_UTIL).write_text(f"lore{build_both.EXE}\n")
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 1
        assert "unit-suite started" not in _steps(directory)
        assert "smoke-suite started" not in _steps(directory)
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize("replaced", ["", "lore", "loreserver", "library"])
def test_an_artifact_replaced_after_the_script_s_check_fails_the_smoke_session(
    scratch_dir, replaced
):
    """An artifact that a build without `test-util` writes again after the script checked the
    binaries' build, before the smoke suite starts, ends the smoke session, which runs no test, and
    the script exits with its status. With nothing replaced, the session collects its tests."""
    build_both = _build_both()
    names = {
        "lore": f"lore{EXE}",
        "loreserver": f"loreserver{EXE}",
        "library": build_both.LIBRARY,
    }
    directory = scratch_dir("build-both-stand-in", create=True)
    (directory / build_both_stand_in.REPLACED_BEFORE_THE_SUITE).write_text(
        names.get(replaced, "")
    )
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        expected = pytest.ExitCode.USAGE_ERROR if replaced else pytest.ExitCode.OK
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == expected
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "selected, state",
    [("", "")]
    + [
        (name, state)
        for name in ("lore", "loreserver", "library")
        for state in ("unmarked", "absent")
    ],
)
@pytest.mark.parametrize("named_by", ["options", "variables"])
def test_a_session_expecting_test_util_fails_on_an_artifact_absent_or_built_without_it(
    scratch_dir, selected, state, named_by
):
    """Where the run expects `test-util`, as `build-both.py` runs the smoke suite, a binary option
    or variable that names a binary or `liblore` built without it, or a file that doesn't exist,
    ends the session as a usage error before it runs a test. With every artifact built with it, the
    session collects its tests."""
    directory = scratch_dir("elsewhere-build", create=True)
    paths = {
        "lore": directory / f"lore{EXE}",
        "loreserver": directory / f"loreserver{EXE}",
        "library": directory / _build_both().LIBRARY,
    }
    for name, path in paths.items():
        if name != selected:
            path.write_bytes(build_both_stand_in.BUILT_WITH_TEST_UTIL)
        elif state == "unmarked":
            path.write_bytes(build_both_stand_in.BUILT_WITHOUT_TEST_UTIL)
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in build_both_stand_in.SMOKE_VARIABLES
    }
    env[build_both_stand_in.EXPECTS_TEST_UTIL] = "1"
    options = []
    if named_by == "options":
        options = [
            f"--lore-client-binary={paths['lore']}",
            f"--lore-server-binary={paths['loreserver']}",
        ]
    else:
        env["LORE_EXECUTABLE_PATH"] = str(paths["lore"])
        env["LORE_SERVER_EXECUTABLE_PATH"] = str(paths["loreserver"])
        env["LORE_LIBRARY_PATH"] = str(paths["library"])
    code = build_both_stand_in.run_session(options, env, directory / "basetemp")
    assert code == (pytest.ExitCode.USAGE_ERROR if selected else pytest.ExitCode.OK)


@pytest.mark.smoke
def test_the_builds_and_the_unit_suite_compile_through_the_compiler_wrapper(
    scratch_dir,
):
    """Both builds and the unit suite name the wrapper, compiled into the target directory, as
    both compiler wrappers, with the repository's root."""
    directory = scratch_dir("build-both-stand-in", create=True)
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 0
        for step in ("test-build", "binary-build", "unit-suite"):
            given = json.loads((directory / f"{step}-environment").read_text())
            wrapper = Path(given["RUSTC_WRAPPER"])
            assert given["RUSTC_WORKSPACE_WRAPPER"] == str(wrapper)
            assert wrapper.is_file()
            assert wrapper.is_relative_to(directory / "target" / "lore-crate-flags")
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
    script = _start_build_both(directory, blocks="", on_signal="ends", grace=SHORT)
    try:
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 1
        assert not (directory / "test-build-started").exists()
        assert not (directory / "binary-build-started").exists()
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
        directory, blocks="", on_signal="ends", grace=LONGER_THAN_THE_TEST
    )
    try:
        _wait_for_step(script, started)
        _send(script, interrupt=False)
        assert script.wait(timeout=EXITS_WITHIN_SECONDS) == 128 + signal.SIGTERM
        assert not _running(int(started.read_text()))
        assert not (directory / "test-build-started").exists()
        assert not (directory / "binary-build-started").exists()
    finally:
        _end(script)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "pytest_args, selects",
    [
        ([], ["scripts/test/", "-m", "smoke and not slow"]),
        (["-n", "8", "-k", "clone"], ["scripts/test/", "-m", "smoke and not slow"]),
        (["-m", "slow", "lore"], ["scripts/test/", "-m", "smoke and not slow"]),
        (["scripts/test/test_build_both.py"], []),
        (
            [
                "scripts/test/test_build_both.py::test_the_job_option_reaches_both_builds"
            ],
            [],
        ),
        (["-n", "4", "scripts/test/link"], []),
    ],
)
def test_the_smoke_suite_runs_the_tests_its_options_name_else_those_marked_smoke_and_not_slow(
    pytest_args, selects
):
    """The suite runs with its default binary options, which name the binaries in `debug` in the
    target directory, where the binaries' build wrote them."""
    command = _build_both().smoke_suite(pytest_args)
    assert command == ["uv", "run", "pytest", *selects, *pytest_args]
    assert not any(
        arg.startswith(("--lore-client-binary", "--lore-server-binary"))
        for arg in command
    )
