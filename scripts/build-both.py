#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Build the unit tests and the smoke binaries in one target directory, then run the suites.

The script runs two builds, one after the other, in the target directory that `cargo metadata`
reports from the repository's root (`target`, unless `CARGO_TARGET_DIR`,
`CARGO_BUILD_TARGET_DIR` or `build.target-dir` names another):

- the unit tests' build, `cargo test --no-run`, from which `cargo unit` runs the unit tests;
- the binaries' build, `cargo smoke-binaries`, an alias in `.cargo/config.toml` that builds the
  binaries `lore` and `loreserver` and the library `liblore` with the features of the unit tests'
  build, `test-util` among them, into `<target dir>/debug` (`.exe` on Windows). Cargo reuses
  what the unit tests' build compiled, so this build compiles the binaries and `liblore` alone,
  and a `cargo test --no-run` or `cargo unit` after it compiles nothing.

A plain `cargo build` writes the same paths without `test-util`, and `liblore`, and on Windows each
executable, has one file in `<target dir>/debug/deps` for both builds, whose name carries no hash.
So before the binaries' build the script removes each of those files that wasn't built with
`test-util`, which that build then writes again however fresh cargo takes it to be, and after it
checks that the binaries and `liblore` in `<target dir>/debug` were built with `test-util`, from
the version slot each holds (`scripts/test/artifact_variant.py`). A file it can't remove, as
Windows refuses for an executable that runs, ends the script with exit status 1.

Both builds, and the `cargo unit` of `--unit`, compile the workspace's crates through the compiler
wrapper `scripts/lore-crate-flags/lore-crate-flags.rs`, with the environment
`scripts/lore-crate-flags/cargo.py` gives them, as `python3 scripts/lore-crate-flags/cargo.py`
runs a cargo command. Where the wrapper isn't compiled yet, the script compiles it first, as a
process it started, which a signal stops as it stops a build. `--jobs` passes `-j` to both builds.

`--unit` then runs the unit suite (`cargo unit`), and `--smoke` the smoke suite (`uv run pytest
scripts/test/ -m "smoke and not slow"` and the options after `--`), whose default
`--lore-client-binary` and `--lore-server-binary`, `debug`, name the binaries and `liblore` the
binaries' build wrote. The smoke suite runs without `LORE_EXECUTABLE_PATH`,
`LORE_SERVER_EXECUTABLE_PATH` and `LORE_LIBRARY_PATH`, which would name other binaries and another
`liblore`, and with `LORE_SMOKE_EXPECTS_TEST_UTIL` set, so that the smoke session ends before its
tests unless the `lore`, `loreserver` and `liblore` it resolves, whichever option or variable names
them, were built with `test-util`, the C API's tests fail without `liblore` rather than skip, and
`test_liblore_tls.py` checks that it was built with `test-util`. Where the options after `--` name
a test file, directory or node ID in `scripts/test/`, the suite runs every test of those, whatever
its marks, and where they hold a `-m` of their own, only the tests it selects. The exit status is
the unit tests' build's where it failed, else 1 where a file built without `test-util` can't be
removed, else the binaries' build's, else 1 where an artifact the smoke suite runs wasn't built
with `test-util`, else the unit suite's, else the smoke suite's, else 0; a process a signal ended
counts as 128 plus the signal.

Ctrl+C, and Ctrl+Break on Windows, stops the running cargo or pytest, and each ends as it sees fit
(the smoke suite stops its servers first). On Linux and macOS the terminal's SIGINT reaches them as
it reaches the script. On Windows each process the script starts runs in a process group of its
own, which a console's Ctrl+C doesn't reach, and the script sends it Ctrl+Break: a console can
stop delivering an event at a process that has ended but that it still lists, and the processes
listed after that one then miss it. A Ctrl+Break pressed at the console reaches them as well, so
they get it twice. If Ctrl+C or Ctrl+Break stops the script while the script starts a process,
the script kills that process at once, since the interrupt can miss it. The script starts nothing
more, waits up to 30 seconds for every process it started to end, kills those left, and exits with
130. On SIGTERM, also one that comes while the script starts a process, it terminates every
process it started, waits and kills in the same way, and exits with 143. Output whose reader has
stopped reading doesn't hold up a stop: the script writes its messages from threads that hold no
lock its exit needs, waits for them only where it also looks for a stop, and signals and kills
before it says so.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def _crate_flags():
    """`scripts/lore-crate-flags/cargo.py` as a module, which runs nothing on import."""
    path = ROOT / "scripts" / "lore-crate-flags" / "cargo.py"
    spec = importlib.util.spec_from_file_location("lore_crate_flags_cargo", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CRATE_FLAGS = _crate_flags()


def _artifact_variant():
    """`scripts/test/artifact_variant.py` as a module, which runs nothing on import."""
    path = ROOT / "scripts" / "test" / "artifact_variant.py"
    spec = importlib.util.spec_from_file_location("lore_artifact_variant", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ARTIFACT_VARIANT = _artifact_variant()
EXE = ".exe" if sys.platform == "win32" else ""
LIBRARY = {"win32": "lore.dll", "darwin": "liblore.dylib"}.get(sys.platform, "liblore.so")
# What the smoke suite runs and loads from `<target dir>/debug`.
SMOKE_ARTIFACTS = ("lore" + EXE, "loreserver" + EXE, LIBRARY)
TEST_BUILD = ["test", "--no-run"]
BINARY_BUILD = ["smoke-binaries"]
SMOKE_SUITE = ["uv", "run", "pytest"]
SMOKE_TESTS = ROOT / "scripts" / "test"
SMOKE_MARKS = "smoke and not slow"
# The variables that name the binaries the smoke suite runs ahead of `--lore-client-binary` and
# `--lore-server-binary`, and the `liblore` its tests use ahead of the one beside the client
# binary. The smoke suite runs without them, so that it runs the binaries and `liblore` the
# binaries' build wrote.
BINARY_VARIABLES = (
    "LORE_EXECUTABLE_PATH",
    "LORE_SERVER_EXECUTABLE_PATH",
    "LORE_LIBRARY_PATH",
)
# The command that runs cargo.
CARGO = ["cargo"]
# The signals that stop the script: Ctrl+C (and Ctrl+Break on Windows), which a terminal sends to
# every process in its foreground process group, on Linux and macOS the processes the script
# started among them, and SIGTERM, which is sent to the script alone.
INTERRUPTS = (signal.SIGINT,) + ((signal.SIGBREAK,) if sys.platform == "win32" else ())
STOP_SIGNALS = INTERRUPTS + (signal.SIGTERM,)
# How the script starts a process: on Windows in a process group of its own, so that the script
# can send it Ctrl+Break (`pass_on_interrupt`).
OWN_PROCESS_GROUP = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    if sys.platform == "win32"
    else {}
)
# How long the processes the script started have to end once a signal has stopped the script,
# before it kills them, and how long it then waits for each to go.
GRACE_SECONDS = 30.0
KILL_WAIT_SECONDS = 10.0
# How often the script looks whether a process has ended or a signal has stopped it.
POLL_SECONDS = 0.1
# The exit status of a Windows process that a console's Ctrl+C or Ctrl+Break ended.
STATUS_CONTROL_C_EXIT = 0xC000013A

# Every process the script started, so that a signal that stops the script stops them too.
CHILDREN: list[subprocess.Popen] = []
# The thread that writes the script's last message, once the thread of the message before it has
# written its own (`say`), so that it ends last.
LAST_MESSAGE: threading.Thread | None = None

# The first signal that stopped the script, once one has.
STOPPED_BY: int | None = None


def target_dir() -> Path:
    """The target directory cargo uses here: `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`,
    `build.target-dir`, else `target`. The smoke tests' `--lore-client-binary` and
    `--lore-server-binary` find the binaries the same way (`scripts/test/conftest.py`)."""
    proc = start(
        CARGO + ["metadata", "--format-version", "1", "--no-deps"],
        stdout=subprocess.PIPE,
    )
    while True:
        check_stopped()
        try:
            out, _ = proc.communicate(timeout=POLL_SECONDS)
            break
        except subprocess.TimeoutExpired:
            pass
    # A console's Ctrl+Break ends cargo as well.
    note_end(proc)
    check_stopped()
    if proc.returncode:
        raise subprocess.CalledProcessError(proc.returncode, proc.args)
    return Path(json.loads(out)["target_directory"])


def without_test_util(binaries: Path) -> list[Path]:
    """The artifacts of `SMOKE_ARTIFACTS` in `binaries` that are missing or weren't built with
    `test-util`."""
    return [
        path
        for name in SMOKE_ARTIFACTS
        if ARTIFACT_VARIANT.lacks_test_util_mark(path := binaries / name)
    ]


def remove_from_deps(binaries: Path) -> None:
    """Removes the file of each artifact of `SMOKE_ARTIFACTS` in `<binaries>/deps`, where its
    name carries no hash, that is empty or wasn't built with `test-util`, so that the next build writes it
    however fresh cargo takes it to be. Raises `OSError` where one can't be removed."""
    for name in SMOKE_ARTIFACTS:
        path = binaries / "deps" / name
        if path.exists() and ARTIFACT_VARIANT.lacks_test_util_mark(path):
            path.unlink()


def smoke_suite(pytest_args: list[str]) -> list[str]:
    """The command that runs the smoke suite with `pytest_args`: the tests in `scripts/test/` that
    `SMOKE_MARKS` selects, or an `-m` in `pytest_args`, since pytest uses the last one. Where an
    argument names a test file, directory or node ID in it, every test of those, unless an `-m` in
    `pytest_args` selects some."""
    names_tests = any(
        not arg.startswith("-")
        and (path := ROOT / arg.split("::")[0]).resolve().is_relative_to(SMOKE_TESTS)
        and path.exists()
        for arg in pytest_args
    )
    selection = [] if names_tests else ["scripts/test/", "-m", SMOKE_MARKS]
    return SMOKE_SUITE + selection + pytest_args


def status(code: int) -> int:
    """An exit status as a shell reports it: a process a signal ended gives 128 plus the signal."""
    return 128 - code if code < 0 else code


class Stopped(Exception):
    """A signal stopped the script: the signal in `args[0]`."""


def on_stop_signal(signum: int, _frame) -> None:
    """Records the first signal that stops the script. The main thread acts on it where it next
    checks (`check_stopped`), so that the handler does nothing that could wait."""
    global STOPPED_BY
    if STOPPED_BY is None:
        STOPPED_BY = signum


def check_stopped() -> None:
    """Raises `Stopped` once a signal has stopped the script."""
    if STOPPED_BY is not None:
        raise Stopped(STOPPED_BY)


def note_end(proc: subprocess.Popen) -> None:
    """Stops the script where `proc` has ended of a console's Ctrl+Break. A console sends
    the event to every process attached to it, each on a thread of its own, so the script can see
    `proc` end of it before its own handler has run."""
    global STOPPED_BY
    if proc.returncode == STATUS_CONTROL_C_EXIT and STOPPED_BY is None:
        STOPPED_BY = signal.SIGINT


def start(cmd: list[str], **kwargs) -> subprocess.Popen:
    """Starts `cmd` (`OWN_PROCESS_GROUP`) once the script's messages are written
    (`wait_for_messages`), so that they come before what `cmd` writes, unless a signal has stopped
    the script. Where an interrupt stops the script while it starts `cmd`, the script kills the
    process at once, whether the interrupt reached it or not, waits for it (`reap`) and stops: an
    interrupt can come before the process exists, and so miss it. On Windows it first sends
    Ctrl+Break to the process's group (`pass_on_interrupt`), which reaches a program the process
    has already started as its child. Another signal, which reached the script alone, it stops on
    and leaves the process to `stop_children`, which sends the signal on and gives the process its
    time to end."""
    wait_for_messages()
    check_stopped()
    proc = subprocess.Popen(cmd, cwd=ROOT, **OWN_PROCESS_GROUP, **kwargs)
    CHILDREN.append(proc)
    try:
        check_stopped()
    except Stopped as stopped:
        if stopped.args[0] in INTERRUPTS:
            if sys.platform == "win32":
                pass_on_interrupt(proc)
            proc.kill()
            reap(proc)
        raise
    return proc


def reap(proc: subprocess.Popen) -> None:
    """Waits for `proc`, which the script has killed, for at most `KILL_WAIT_SECONDS`."""
    try:
        proc.wait(timeout=KILL_WAIT_SECONDS)
    except subprocess.TimeoutExpired:
        pass


def wait(proc: subprocess.Popen) -> int:
    """Waits for `proc` to end and returns its exit status, or raises `Stopped` as soon as a signal
    stops the script. It polls, since the signal handler only records the signal and a blocking
    `Popen.wait` returns only when `proc` ends."""
    while True:
        check_stopped()
        if proc.poll() is not None:
            note_end(proc)
            check_stopped()
            return status(proc.returncode)
        time.sleep(POLL_SECONDS)


def drop(fd: int) -> None:
    """Points the file descriptor `fd` at the null device, as when its reader has gone: what is
    written to it later is dropped, and the script's exit, which flushes the stream on it, doesn't
    fail."""
    devnull = os.open(os.devnull, os.O_WRONLY)
    os.dup2(devnull, fd)
    os.close(devnull)


def write_all(fd: int, data: bytes) -> None:
    """Writes `data` to the file descriptor `fd` with `os.write`, which holds no lock of the
    stream on `fd` while it waits for the reader. Where `fd` can't be written, as when its reader
    has gone, it drops `data` and what is written to `fd` later (`drop`)."""
    try:
        while data:
            data = data[os.write(fd, data) :]
    except OSError:
        drop(fd)


def say(stream, line: str) -> None:
    """Writes `line` and a newline to `stream` (`write_all`) from a thread of its own, once the
    script's earlier messages are written, so that output whose reader has stopped reading holds
    up that thread alone. Where no thread can start, as when the system can start no more, the
    line is dropped, so that a stop goes on to its wait and kill."""
    global LAST_MESSAGE
    fd = stream.fileno()
    data = f"{line}\n".encode(errors="replace")
    before = LAST_MESSAGE

    def run() -> None:
        if before is not None:
            before.join()
        write_all(fd, data)

    t = threading.Thread(target=run, daemon=True)
    try:
        t.start()
    except RuntimeError:
        return
    LAST_MESSAGE = t


def wait_for_messages() -> None:
    """Waits until the script's messages are written, the last of them after the others (`say`),
    or raises `Stopped` as soon as a signal stops the script."""
    while LAST_MESSAGE is not None and LAST_MESSAGE.is_alive():
        check_stopped()
        LAST_MESSAGE.join(POLL_SECONDS)


def tell(message: str) -> None:
    """Writes `message` to stderr (`say`)."""
    say(sys.stderr, f"build-both.py: {message}")


def pass_on_interrupt(proc: subprocess.Popen) -> None:
    """Sends Ctrl+Break to `proc`, a process the script started on Windows in a process group of
    its own. Where the console can't deliver it, as when the script has no console, the kill that
    follows ends `proc`."""
    try:
        proc.send_signal(signal.CTRL_BREAK_EVENT)
    except OSError:
        pass


def stop_children(signum: int) -> None:
    """Stops every process the script started that still runs, after `signum` stopped the script.
    SIGTERM the script sends on. Ctrl+C reached them from the terminal on Linux and macOS, and on
    Windows the script sends Ctrl+Break on (`pass_on_interrupt`). It waits up to `GRACE_SECONDS`
    for them to end, kills those left, and waits for those in turn, for a bounded time. It signals
    and kills before it says so, and waits for its messages for a bounded time, so that output
    whose reader has stopped reading doesn't hold up the stop."""
    running = [proc for proc in CHILDREN if proc.poll() is None]
    for proc in running:
        if signum not in INTERRUPTS:
            proc.send_signal(signum)
        elif sys.platform == "win32":
            pass_on_interrupt(proc)
    if running:
        tell(
            f"stopping; waiting up to {GRACE_SECONDS:.0f} s for "
            + ", ".join(" ".join(proc.args) for proc in running)
        )
    deadline = time.monotonic() + GRACE_SECONDS
    while any(proc.poll() is None for proc in running) and time.monotonic() < deadline:
        time.sleep(POLL_SECONDS)
    left = [proc for proc in running if proc.poll() is None]
    for proc in left:
        proc.kill()
    if left:
        tell("killed " + ", ".join(" ".join(proc.args) for proc in left))
    for proc in left:
        reap(proc)
    if LAST_MESSAGE is not None:
        LAST_MESSAGE.join(timeout=POLL_SECONDS)


def run_compiler(cmd: list[str]) -> None:
    """Runs the command `cmd` that compiles the compiler wrapper as the script runs a build
    (`start`, `wait`), so that a signal stops it, and raises `subprocess.CalledProcessError` where
    it fails."""
    code = wait(start(cmd))
    if code:
        raise subprocess.CalledProcessError(code, cmd)


def build_in_turn(builds: dict[str, list[str]], env: dict[str, str]) -> int:
    """Runs `builds`, each a name and its command, one after the other with `env`, and returns the
    exit status of the first that fails, which ends the run, else 0."""
    for name, cmd in builds.items():
        say(sys.stdout, f"[{name}] {' '.join(cmd)}")
        code = wait(start(cmd, env=env))
        if code:
            return code
    return 0


def main() -> int:
    # A signal the script inherits ignored, as a shell starts a command in the background, stays
    # ignored, as Python leaves SIGINT.
    for signum in STOP_SIGNALS:
        if signal.getsignal(signum) is not signal.SIG_IGN:
            signal.signal(signum, on_stop_signal)
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument(
        "--jobs", "-j", help="pass -j with this value to both builds, as cargo reads it"
    )
    ap.add_argument(
        "--verbose", "-v", action="store_true", help="pass -v to both builds"
    )
    ap.add_argument(
        "--timings", action="store_true", help="pass --timings to both builds"
    )
    ap.add_argument(
        "--unit",
        action="store_true",
        help="then run the unit suite (cargo unit, through the compiler wrapper)",
    )
    ap.add_argument(
        "--smoke",
        action="store_true",
        help="then run the smoke suite against the binaries the binaries' build wrote, "
        "with the options after --",
    )
    ap.add_argument("pytest_args", nargs="*", help=argparse.SUPPRESS)
    a = ap.parse_args()
    if a.pytest_args and not a.smoke:
        ap.error(
            f"options for the smoke suite without --smoke: {' '.join(a.pytest_args)}"
        )
    target = target_dir()
    try:
        wrapped = CRATE_FLAGS.wrapped_environment(
            dict(os.environ), target / CRATE_FLAGS.NAME, [], run_compiler
        )
    except subprocess.CalledProcessError as error:
        tell(f"compiling the compiler wrapper failed: exit {error.returncode}")
        return status(error.returncode)
    cargo_args = (
        (["-j", a.jobs] if a.jobs is not None else [])
        + (["-v"] if a.verbose else [])
        + (["--timings"] if a.timings else [])
    )
    binaries = target / "debug"
    code = build_in_turn({"tests": CARGO + TEST_BUILD + cargo_args}, wrapped)
    if code:
        return code
    try:
        remove_from_deps(binaries)
    except OSError as error:
        tell(f"can't remove a file built without test-util: {error}")
        return 1
    code = build_in_turn({"binaries": CARGO + BINARY_BUILD + cargo_args}, wrapped)
    if code:
        return code
    stale = without_test_util(binaries)
    if stale:
        tell("built without test-util: " + ", ".join(map(str, stale)))
        return 1
    say(
        sys.stdout,
        f"binaries: {binaries / ('lore' + EXE)}, {binaries / ('loreserver' + EXE)}",
    )
    if a.unit:
        code = wait(start(CARGO + ["unit"], env=wrapped))
    if a.smoke:
        env = {k: v for k, v in os.environ.items() if k not in BINARY_VARIABLES}
        env[ARTIFACT_VARIANT.EXPECTS_TEST_UTIL] = "1"
        smoke = wait(start(smoke_suite(a.pytest_args), env=env))
        code = code or smoke
    return code


def run() -> int:
    """Runs `main` and waits for the script's messages, and where a signal stops the script, stops
    every process it started. Returns the script's exit status: 130 after Ctrl+C or Ctrl+Break,
    and 128 plus the signal after another. Where `main` raises another error, as when the system
    can start no more processes, it terminates every process it started as SIGTERM does, then
    raises the error on."""
    try:
        code = main()
        wait_for_messages()
        return code
    except Stopped as stopped:
        signum = stopped.args[0]
        stop_children(signum)
        return 130 if signum in INTERRUPTS else 128 + signum
    except Exception:
        stop_children(signal.SIGTERM)
        raise


if __name__ == "__main__":
    sys.exit(run())
