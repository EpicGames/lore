#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Build the smoke binaries and the unit tests at once, within one job limit.

The smoke tests run the `lore` and `loreserver` binaries without test hooks; the unit tests
need the crates' test hooks. Cargo locks the `release` directory of a target directory for
the whole of a build, so in one target directory a second release build starts only when the first
has finished. This script runs the two builds side by side, in two target directories:

- the smoke binaries, `cargo build --release -p lore-client -p lore-server --bin lore --bin
  loreserver`, in `<target dir>/smoke`, so they are `target/smoke/release/lore` and
  `target/smoke/release/loreserver` (`.exe` on Windows);
- the unit tests, `cargo test --release --no-run`, in the target directory itself, from where
  `cargo unit`, which builds what `cargo test --release` builds, runs them.

Both builds, and the `cargo unit` of `--unit`, compile the workspace's crates through the compiler
wrapper `scripts/lore-crate-flags/lore-crate-flags.rs`, with the environment
`scripts/lore-crate-flags/cargo.py` gives them, as `python3 scripts/lore-crate-flags/cargo.py`
runs a cargo command: the smoke build with the wrapper compiled into its own target directory, as
`cargo.py` compiles it for a command with that `--target-dir`, so that cargo reuses one build
for the other. Where the wrapper isn't compiled yet, the script compiles it first, as a process it
started, which a signal stops as it stops a build.

Both cargo processes take their jobs from one job server, which this script creates with the job
limit: `--jobs`, else `CARGO_BUILD_JOBS`, else `build.jobs` in the cargo configuration files cargo
reads in the repository's root and the files they include, each read as cargo reads it (a
negative number leaves that many processors free), else the processors available to the process
(its CPU affinity, and on Linux the CPU quotas of its cgroup and of those above it), at most
4096. Cargo joins a job server it inherits through `CARGO_MAKEFLAGS` (the GNU make protocol), and
so does every rustc process it starts, for its code generation threads: the two builds together
run as many jobs as one build would. A process started by the job server's owner holds one job
without a token, so the server holds two tokens less than the limit, and gets one more when the
first build ends. On Linux and macOS the server is a pipe whose two ends both processes inherit;
on Windows, a named semaphore. With a limit of one job, the builds run one after the other. The
builds run without a job server the script inherits (`CARGO_MAKEFLAGS`, `MAKEFLAGS`, `MFLAGS`),
as when `make` runs it, so that cargo keeps to the script's job limit.
Where the builds run at once, the script relays each build's output, every line with the build's
name, and once both builds have ended it waits up to 10 seconds for the end of that output, which
a process a build started can hold open, then goes on while the relays copy what that process
still writes.

`--unit` then runs the unit suite (`cargo unit`), and `--smoke` the smoke suite against
the binaries just built (`uv run pytest scripts/test/ --lore-client-binary=smoke
--lore-server-binary=smoke`, and the options after `--`), without `LORE_EXECUTABLE_PATH` and
`LORE_SERVER_EXECUTABLE_PATH`, which would name other binaries. Where the options after `--` name
a test file or node ID in `scripts/test/`, the suite runs those in place of the whole directory.
The exit status is the smoke build's where it failed, else the unit tests' build's, else the unit
suite's, else the smoke suite's, else 0; a process a signal ended counts as 128 plus the signal.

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
process it started, waits and kills in the same way, and exits with 143. Output whose reader has stopped reading doesn't hold up a stop: the script writes its
messages, and relays the builds' output, from threads that hold no lock its exit needs, waits for
them only where it also looks for a stop, and signals and kills before it says so.

A dependency that the two builds compile with the same features and flags is compiled in each
directory: the first build from empty target directories does more work than one build would, and
`target/smoke` takes the disk space of a build of the smoke binaries.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import math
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
EXE = ".exe" if sys.platform == "win32" else ""
SMOKE_BUILD = [
    "build",
    "--release",
    "-p",
    "lore-client",
    "-p",
    "lore-server",
    "--bin",
    "lore",
    "--bin",
    "loreserver",
]
TEST_BUILD = ["test", "--release", "--no-run"]
SMOKE_SUITE = [
    "uv",
    "run",
    "pytest",
    "--lore-client-binary=smoke",
    "--lore-server-binary=smoke",
]
SMOKE_TESTS = ROOT / "scripts" / "test"
# The variables that name the binaries the smoke suite runs ahead of `--lore-client-binary` and
# `--lore-server-binary`. The smoke suite runs without them, so that it runs the smoke binaries.
BINARY_VARIABLES = ("LORE_EXECUTABLE_PATH", "LORE_SERVER_EXECUTABLE_PATH")
# The variables through which cargo joins a job server it inherits, in place of keeping to its own
# job limit. The builds run without those the script inherits, as when `make` runs it.
JOBSERVER_VARIABLES = ("CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS")
# The command that runs cargo.
CARGO = ["cargo"]
# The file that names the cgroup of this process on Linux, and where the cgroups are mounted.
PROC_CGROUP = Path("/proc/self/cgroup")
CGROUP_ROOT = Path("/sys/fs/cgroup")
# The largest job limit: a pipe holds at least a page, 4096 bytes, on Linux and macOS, so the job
# server's pipe has room for every token it hands out, two fewer than the limit and one more when
# the first build ends, and no write to it waits.
MAX_JOBS = 4096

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
# How long the script waits for the end of the builds' output once both builds have ended: a
# process a build started can hold it open, and the relays go on copying what that process writes.
OUTPUT_WAIT_SECONDS = 10.0
# How often the script looks whether a process has ended or a signal has stopped it.
POLL_SECONDS = 0.1
# The exit status of a Windows process that a console's Ctrl+C or Ctrl+Break ended.
STATUS_CONTROL_C_EXIT = 0xC000013A

# Every process the script started, so that a signal that stops the script stops them too, and
# every thread relaying a build's output.
CHILDREN: list[subprocess.Popen] = []
RELAYS: list[threading.Thread] = []
# The thread that writes the script's last message, once the thread of the message before it has
# written its own (`say`), so that it ends last.
LAST_MESSAGE: threading.Thread | None = None
# Held by a relay while it writes a line, so that the builds' lines stay whole.
RELAYING = threading.Lock()

# The first signal that stopped the script, once one has.
STOPPED_BY: int | None = None


def cpu_quota() -> int | None:
    """The processors the CPU quotas of this process's cgroup (version 2) and of the cgroups
    above it allow, the least of them, or None where none sets one. A container's processes, and
    those of a systemd service or scope, run under such quotas. The process's cgroup is the path
    `PROC_CGROUP` names below `CGROUP_ROOT`, and a quota is the `cpu.max` file of a cgroup."""
    try:
        lines = PROC_CGROUP.read_text().splitlines()
    except OSError:
        return None
    path = next((line[3:] for line in lines if line.startswith("0::")), None)
    if path is None:
        return None
    group = CGROUP_ROOT / path.lstrip("/")
    quotas = []
    for directory in (group, *group.parents):
        try:
            quota, period = (directory / "cpu.max").read_text().split()
            if quota != "max":
                quotas.append(max(1, int(quota) // int(period)))
        except (OSError, ValueError):
            pass
        if directory == CGROUP_ROOT:
            break
    return min(quotas, default=None)


def available_processors() -> int:
    """The processors this process may use: its CPU affinity and, on Linux, its `cpu_quota`."""
    if hasattr(os, "process_cpu_count"):
        n = os.process_cpu_count() or 1
    elif hasattr(os, "sched_getaffinity"):
        n = len(os.sched_getaffinity(0))
    else:
        n = os.cpu_count() or 1
    quota = cpu_quota()
    return n if quota is None else min(n, quota)


def configured_jobs() -> str | None:
    """`build.jobs` in the cargo configuration files that cargo reads in the repository's root
    and the files they include, or None where none sets it, as `configured` in
    `scripts/lore-crate-flags/cargo.py` reads it."""
    setting = CRATE_FLAGS.configured("jobs")
    return None if setting is None else str(setting[0])


def job_limit(value: str | None) -> int:
    """The job limit `value` (else `CARGO_BUILD_JOBS`, else `configured_jobs`) names, as cargo
    reads `-j`: a count up to `MAX_JOBS`, a negative number of processors to leave free, or
    `default`. One that counts processors is at most `MAX_JOBS`."""
    if value is None:
        value = os.environ.get("CARGO_BUILD_JOBS") or configured_jobs() or "default"
    if value == "default":
        return min(available_processors(), MAX_JOBS)
    try:
        n = int(value)
    except ValueError:
        n = 0
    if n == 0 or n > MAX_JOBS:
        raise SystemExit(
            f"build-both.py: {value!r} is not a valid job limit, which is at most {MAX_JOBS}"
        )
    return min(max(1, available_processors() + n), MAX_JOBS) if n < 0 else n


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


class JobServer:
    """A GNU make job server with `tokens` tokens. A process joins it through the environment
    `env` returns and, on Linux and macOS, by inheriting the descriptors in `fds`."""

    def __init__(self, tokens: int):
        if sys.platform == "win32":
            import ctypes

            self._kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            self._kernel32.CreateSemaphoreW.restype = ctypes.c_void_p
            self._kernel32.ReleaseSemaphore.argtypes = [
                ctypes.c_void_p,
                ctypes.c_long,
                ctypes.c_void_p,
            ]
            name = f"lore_build_both_{os.getpid()}"
            # Room for every token the server can hand out: the initial ones and the one added
            # when the first build ends.
            self._sem = self._kernel32.CreateSemaphoreW(None, tokens, tokens + 1, name)
            if not self._sem:
                raise OSError(ctypes.get_last_error(), "CreateSemaphoreW failed")
            self.auth = name
            self.fds: tuple[int, ...] = ()
        else:
            self._r, self._w = os.pipe()
            os.write(self._w, b"+" * tokens)
            self.auth = f"{self._r},{self._w}"
            self.fds = (self._r, self._w)

    def env(self, jobs: int) -> dict[str, str]:
        auth = f"--jobserver-auth={self.auth}"
        fds = "" if sys.platform == "win32" else f" --jobserver-fds={self.auth}"
        return {"CARGO_MAKEFLAGS": f"-j{jobs}{fds} {auth}"}

    def add_token(self) -> None:
        if sys.platform == "win32":
            self._kernel32.ReleaseSemaphore(self._sem, 1, None)
        else:
            os.write(self._w, b"+")


def smoke_suite(pytest_args: list[str]) -> list[str]:
    """The command that runs the smoke suite with `pytest_args`: every test in `scripts/test/`,
    unless an argument names a test file, directory or node ID in it."""
    names_tests = any(
        not arg.startswith("-")
        and (path := ROOT / arg.split("::")[0]).resolve().is_relative_to(SMOKE_TESTS)
        and path.exists()
        for arg in pytest_args
    )
    return SMOKE_SUITE + ([] if names_tests else ["scripts/test/"]) + pytest_args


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


def wait_for_thread(thread: threading.Thread, deadline: float = math.inf) -> None:
    """Waits for `thread` to end, at most until `deadline` (a `time.monotonic` time), or raises
    `Stopped` as soon as a signal stops the script."""
    while thread.is_alive() and time.monotonic() < deadline:
        check_stopped()
        thread.join(POLL_SECONDS)


def wait_for_messages() -> None:
    """Waits until the script's messages are written, the last of them after the others (`say`),
    or raises `Stopped` as soon as a signal stops the script."""
    if LAST_MESSAGE is not None:
        wait_for_thread(LAST_MESSAGE)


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
    and kills before it says so, and waits for its messages and the builds' output for a bounded
    time, so that output whose reader has stopped reading doesn't hold up the stop."""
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
    for thread in RELAYS + ([LAST_MESSAGE] if LAST_MESSAGE is not None else []):
        thread.join(timeout=POLL_SECONDS)


def relay(proc: subprocess.Popen, prefix: bytes) -> None:
    """Writes each line of the process's output to stdout with its prefix (`write_all`), so the
    two builds' lines stay apart. Where stdout can't be written, as when its reader has gone, it
    reads on and drops the lines, so the process never blocks on a full pipe."""

    def run() -> None:
        fd = sys.stdout.fileno()
        for line in iter(proc.stdout.readline, b""):
            with RELAYING:
                write_all(fd, prefix + line)

    t = threading.Thread(target=run, daemon=True)
    t.start()
    RELAYS.append(t)


def run_compiler(cmd: list[str]) -> None:
    """Runs the command `cmd` that compiles the compiler wrapper as the script runs a build
    (`start`, `wait`), so that a signal stops it, and raises `subprocess.CalledProcessError` where
    it fails."""
    code = wait(start(cmd))
    if code:
        raise subprocess.CalledProcessError(code, cmd)


def build_in_turn(builds: dict[str, tuple[list[str], dict[str, str]]]) -> int:
    """Runs `builds`, each a command and its environment, one after the other, each with one job,
    and returns the exit status of the first that fails, which ends the run, else 0."""
    for name, (cmd, env) in builds.items():
        cmd = cmd + ["-j", "1"]
        say(sys.stdout, f"[{name}] {' '.join(cmd)}")
        code = wait(start(cmd, env=env))
        if code:
            return code
    return 0


def build_at_once(
    builds: dict[str, tuple[list[str], dict[str, str]]], jobs: int
) -> int:
    """Runs `builds`, each a command and its environment, at once, taking their jobs from one job
    server with `jobs` jobs, relays their
    output, and returns the exit status of the first in `builds` that failed, else 0. Each build
    holds one job without a token, so the server starts with one token fewer per build than
    `jobs`, and gets the job of each build that ends while another runs as a token. Once the
    builds have ended it waits up to `OUTPUT_WAIT_SECONDS` for the end of their output, which a
    process a build started can hold open after the build has ended, and then goes on while the
    relays copy what such a process still writes."""
    server = JobServer(jobs - len(builds))
    procs, started, ended = {}, {}, {}
    for name, (cmd, env) in builds.items():
        say(sys.stdout, f"[{name}] {' '.join(cmd)}")
        started[name] = time.monotonic()
        procs[name] = start(
            cmd,
            env=env | server.env(jobs),
            pass_fds=server.fds,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        relay(procs[name], f"[{name}] ".encode())
    while len(ended) < len(procs):
        check_stopped()
        time.sleep(POLL_SECONDS)
        for name, p in procs.items():
            if name not in ended and p.poll() is not None:
                note_end(p)
                ended[name] = time.monotonic()
                if len(ended) < len(procs):
                    server.add_token()
    check_stopped()
    deadline = time.monotonic() + OUTPUT_WAIT_SECONDS
    for r in RELAYS:
        wait_for_thread(r, deadline)
    codes = {name: status(p.returncode) for name, p in procs.items()}
    for name in builds:
        say(
            sys.stdout,
            f"[{name}] exit {codes[name]} after {ended[name] - started[name]:.1f} s",
        )
    return next((codes[n] for n in builds if codes[n]), 0)


def build_environment(environment: dict[str, str]) -> dict[str, str]:
    """`environment` for a build: without a job server it inherits, and with cargo's colours
    where the script writes to a terminal."""
    env = {k: v for k, v in environment.items() if k not in JOBSERVER_VARIABLES}
    if sys.stdout.isatty() and "CARGO_TERM_COLOR" not in env:
        env["CARGO_TERM_COLOR"] = "always"
    return env


def build_both(
    jobs: int,
    smoke_dir: Path,
    cargo_args: list[str],
    smoke_environment: dict[str, str],
    test_environment: dict[str, str],
) -> int:
    """Runs the smoke build into `smoke_dir` with `smoke_environment` and the unit tests' build
    with `test_environment` within `jobs` jobs: at once from two jobs, else one after the other.
    Returns the smoke build's exit status where it failed, else the unit tests' build's."""
    builds = {
        "smoke": (
            CARGO + SMOKE_BUILD + ["--target-dir", str(smoke_dir)] + cargo_args,
            build_environment(smoke_environment),
        ),
        "tests": (CARGO + TEST_BUILD + cargo_args, build_environment(test_environment)),
    }
    if jobs < 2:
        return build_in_turn(builds)
    code = build_at_once(builds, jobs)
    say(
        sys.stdout,
        f"smoke binaries: {smoke_dir / 'release' / ('lore' + EXE)}, "
        f"{smoke_dir / 'release' / ('loreserver' + EXE)}",
    )
    return code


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
        "--jobs",
        "-j",
        help="the job limit of both builds together, as cargo reads -j (default: "
        "CARGO_BUILD_JOBS, else build.jobs in a cargo configuration file, else the "
        "processors available)",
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
        help="then run the smoke suite against the smoke binaries, with the options "
        "after --",
    )
    ap.add_argument("pytest_args", nargs="*", help=argparse.SUPPRESS)
    a = ap.parse_args()
    if a.pytest_args and not a.smoke:
        ap.error(
            f"options for the smoke suite without --smoke: {' '.join(a.pytest_args)}"
        )
    target = target_dir()
    smoke_dir = (target / "smoke").resolve()
    try:
        wrapped = CRATE_FLAGS.wrapped_environment(
            dict(os.environ), target / CRATE_FLAGS.NAME, [], run_compiler
        )
        smoke_wrapped = CRATE_FLAGS.wrapped_environment(
            dict(os.environ), target / "smoke" / CRATE_FLAGS.NAME, [], run_compiler
        )
    except subprocess.CalledProcessError as error:
        tell(f"compiling the compiler wrapper failed: exit {error.returncode}")
        return status(error.returncode)
    cargo_args = (["-v"] if a.verbose else []) + (["--timings"] if a.timings else [])
    code = build_both(job_limit(a.jobs), smoke_dir, cargo_args, smoke_wrapped, wrapped)
    if code:
        return code
    if a.unit:
        code = wait(start(CARGO + ["unit"], env=wrapped))
    if a.smoke:
        env = {k: v for k, v in os.environ.items() if k not in BINARY_VARIABLES}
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
